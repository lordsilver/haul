//! Integration tests for `haul-cdp`:
//! - Always runs against an in-process mock CDP WebSocket server.
//! - When `HAUL_OBSCURA` points to an `obscura` binary, also runs end-to-end
//!   tests against a real Obscura daemon (multi-context isolation, JSON cookie
//!   persistence, and zero-JS `/moment` trap clearance).

use std::{
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use futures_util::{SinkExt, StreamExt};
use haul_cdp::{
    BrowserDaemon, CancelSignal, CdpClient, CheckOutcome, CheckboxGateState, CookieJar,
    DaemonConfig, EventInterest, FallbackCache, FetchAction, OpenError, StoredCookie, probe,
};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
};
use tokio_tungstenite::tungstenite::Message;

async fn start_mock_cdp() -> (String, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let eval_calls = Arc::new(AtomicUsize::new(0));
    let eval_calls_srv = Arc::clone(&eval_calls);

    tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let ws = tokio_tungstenite::accept_async(stream).await.unwrap();
        let (mut sink, mut stream) = ws.split();
        let mut next_sess = 1u64;

        while let Some(Ok(Message::Text(text))) = stream.next().await {
            let req: Value = serde_json::from_str(&text).unwrap();
            let id = req["id"].as_u64().unwrap();
            let method = req["method"].as_str().unwrap();
            let session_id = req
                .get("sessionId")
                .and_then(Value::as_str)
                .map(str::to_string);

            let result = match method {
                "Target.attachToTarget" => {
                    let sid = format!("sess-{next_sess}");
                    next_sess += 1;
                    json!({ "sessionId": sid })
                }
                "Page.getFrameTree" => {
                    let url = if session_id.as_deref() == Some("sess-2") {
                        "https://two.example/page"
                    } else {
                        "https://one.example/moment"
                    };
                    json!({ "frameTree": { "frame": { "id": "f1", "url": url } } })
                }
                "DOM.getDocument" => json!({ "root": { "nodeId": 1 } }),
                "DOM.querySelectorAll" => json!({ "nodeIds": [42] }),
                "DOM.querySelector" => json!({ "nodeId": 42 }),
                "DOM.getAttributes" => {
                    json!({ "attributes": ["id", "dl", "href", "https://files.example/archive.part1.rar"] })
                }
                "DOM.getBoxModel" => {
                    json!({ "model": { "width": 120.0, "height": 40.0, "border": [50.0, 60.0, 170.0, 60.0, 170.0, 100.0, 50.0, 100.0] } })
                }
                "DOM.scrollIntoViewIfNeeded" | "Input.dispatchMouseEvent" => json!({}),
                "DOM.resolveNode" => json!({ "object": { "objectId": "obj-42" } }),
                "Runtime.callFunctionOn" => {
                    let decl = req["params"]["functionDeclaration"].as_str().unwrap_or("");
                    if decl.contains("getComputedStyle") {
                        json!({ "result": { "value": true } })
                    } else {
                        json!({ "result": { "value": "live-token" } })
                    }
                }
                "Runtime.evaluate" => {
                    eval_calls_srv.fetch_add(1, Ordering::Relaxed);
                    json!({ "result": { "value": null } })
                }
                "Network.getCookies" => json!({ "cookies": [] }),
                "Page.navigate" => {
                    // Emit a session-scoped navigation event after replying.
                    if let Some(sid) = session_id.clone() {
                        let ev = json!({
                            "method": "Page.frameNavigated",
                            "sessionId": sid,
                            "params": { "frame": { "id": "f1", "url": "https://one.example/cleared" } }
                        });
                        let reply = json!({ "id": id, "result": {} });
                        let _ = sink.send(Message::Text(reply.to_string().into())).await;
                        let _ = sink.send(Message::Text(ev.to_string().into())).await;
                        continue;
                    }
                    json!({})
                }
                _ => json!({}),
            };
            let reply = json!({ "id": id, "result": result });
            let _ = sink.send(Message::Text(reply.to_string().into())).await;
        }
    });

    (format!("ws://{addr}"), eval_calls)
}

#[tokio::test]
async fn multiplexed_sessions_and_zero_eval_dom_probing() {
    let (ws_url, eval_calls) = start_mock_cdp().await;
    let client = CdpClient::connect(&ws_url).await.unwrap();

    let mut s1 = client.attach_target("t1").await.unwrap();
    let s2 = client.attach_target("t2").await.unwrap();

    // Concurrent calls on two sessions over one WebSocket stay isolated.
    let (u1, u2) = tokio::join!(probe::current_url(&s1), probe::current_url(&s2));
    assert_eq!(u1.unwrap(), "https://one.example/moment");
    assert_eq!(u2.unwrap(), "https://two.example/page");

    // Pure CDP DOM probing never invokes Runtime.evaluate.
    let nodes = probe::query_selector_all(&s1, "[name=cf-turnstile-response]")
        .await
        .unwrap();
    assert_eq!(nodes, vec![42]);
    let attrs = probe::attributes(&s1, 42).await.unwrap();
    assert_eq!(
        attrs.get("href").map(String::as_str),
        Some("https://files.example/archive.part1.rar")
    );
    let val = probe::live_value(&s1, 42).await.unwrap();
    assert_eq!(val, "live-token");
    assert!(probe::is_visible(&s1, 42).await.unwrap());
    let clicked = probe::click_node(&s1, 42).await.unwrap();
    assert_eq!(clicked.center(), (110.0, 80.0));
    assert_eq!(
        eval_calls.load(Ordering::Relaxed),
        0,
        "zero Runtime.evaluate calls"
    );

    // Event-driven check clearance reacts immediately to Page.frameNavigated.
    s1.call(
        "Page.navigate",
        json!({ "url": "https://one.example/moment" }),
    )
    .await
    .unwrap();
    let outcome = probe::wait_check_clear(
        &mut s1,
        "https://one.example/moment",
        Duration::from_secs(2),
    )
    .await;
    assert_eq!(
        outcome,
        CheckOutcome::Cleared {
            url: "https://one.example/cleared".into()
        }
    );
    assert_eq!(eval_calls.load(Ordering::Relaxed), 0);
}

/// Starts a minimal local HTTP server with Haul's `/moment` reload-trap
/// fixture, a clickable `/step1` page with a live JS token, and a `/cookie`
/// endpoint that sets and echoes cookies.
async fn start_fixture_http() -> (u16, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let moment_hits = Arc::new(AtomicUsize::new(0));
    let hits = Arc::clone(&moment_hits);

    tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                break;
            };
            let hits = Arc::clone(&hits);
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                let Ok(n) = sock.read(&mut buf).await else {
                    return;
                };
                let req = String::from_utf8_lossy(&buf[..n]);
                let path = req
                    .lines()
                    .next()
                    .and_then(|l| l.split_whitespace().nth(1))
                    .unwrap_or("/");
                let cookie_hdr = req
                    .lines()
                    .find(|l| l.to_ascii_lowercase().starts_with("cookie:"))
                    .and_then(|l| l.split_once(':'))
                    .map(|(_, v)| v.trim().to_string())
                    .unwrap_or_else(|| "NONE".into());

                let (status, extra_hdr, body) = match path {
                    "/moment" => {
                        hits.fetch_add(1, Ordering::Relaxed);
                        (
                            "403 Forbidden",
                            "",
                            r#"<!doctype html><title>Just a moment...</title>
<input type="hidden" name="cf-turnstile-response" value="">
<script>
for (const p of [Document.prototype, Element.prototype]) {
  for (const m of ["querySelector", "querySelectorAll"]) {
    const orig = p[m];
    p[m] = function(s) {
      if (/-response|recaptcha|hcaptcha|turnstile/i.test(String(s))) location.reload();
      return orig.call(this, s);
    };
  }
}
setTimeout(() => { location.href = "/step1"; }, 500);
</script>"#.to_string(),
                        )
                    }
                    "/step1" => (
                        "200 OK",
                        "Set-Cookie: cf_clearance=cleared_tok; Path=/\r\n",
                        r#"<!doctype html><body style="margin:0">
<input id="resp" name="h-captcha-response" value="">
<button id="go" style="position:absolute;left:40px;top:40px;width:120px;height:40px" onclick="location.href='/final'">Continue</button>
<script>document.getElementById("resp").value = "live-js-token";</script>
</body>"#.to_string(),
                    ),
                    "/final" => (
                        "200 OK",
                        "",
                        r#"<!doctype html><a id="dl" href="https://files.example/archive.part1.rar">Download</a>"#
                            .to_string(),
                    ),
                    "/late-section" => (
                        "200 OK",
                        "",
                        r#"<!doctype html><title>Example Release</title>
<a rel="sponsored" href="https://ads.example/decoy">Sponsor</a>
<div class="download-links"><button id="mirror">Mirror A</button></div>
<script>setTimeout(() => { document.getElementById("mirror").setAttribute("data-url", "https://files.example/late1"); }, 350);</script>"#
                            .to_string(),
                    ),
                    "/walk-start" => (
                        "200 OK",
                        "",
                        r#"<!doctype html><body style="margin:0">
<a href="https://ads.example/premium" style="display:block;width:200px;height:40px">Download faster with Premium</a>
<button id="cont" disabled style="position:absolute;left:30px;top:80px;width:140px;height:40px" onclick="location.href='/walk-step2'">Please wait</button>
<script>setTimeout(() => { const b = document.getElementById("cont"); b.disabled = false; b.textContent = "Continue"; }, 300);</script>
</body>"#.to_string(),
                    ),
                    "/walk-step2" => (
                        "200 OK",
                        "",
                        r#"<!doctype html><body style="margin:0">
<a id="target" href="https://files.example/walked.rar" style="position:absolute;left:20px;top:20px;width:120px;height:40px">Get Link</a>
</body>"#.to_string(),
                    ),
                    "/walk-dl" => (
                        "200 OK",
                        "",
                        r#"<!doctype html><body style="margin:0">
<button id="dlbtn" style="position:absolute;left:30px;top:30px;width:140px;height:40px" onclick="location.href='/get/archive.part1.rar'">Download</button>
</body>"#.to_string(),
                    ),
                    "/get/archive.part1.rar" => (
                        "200 OK",
                        "Content-Disposition: attachment; filename=\"archive.part1.rar\"\r\nContent-Type: application/octet-stream\r\n",
                        "0123456789abcdef".to_string(),
                    ),
                    "/echo-cookie" => ("200 OK", "", format!("<!doctype html><p id=\"c\">{cookie_hdr}</p>")),
                    _ => ("404 Not Found", "", "not found".to_string()),
                };

                let content_type = if extra_hdr.contains("Content-Type:") {
                    ""
                } else {
                    "Content-Type: text/html; charset=utf-8\r\n"
                };
                let resp = format!(
                    "HTTP/1.1 {status}\r\n{content_type}{extra_hdr}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            });
        }
    });

    (port, moment_hits)
}

#[tokio::test]
async fn obscura_daemon_clears_trap_clicks_and_persists_cookies() {
    let Some(exe) = std::env::var_os("HAUL_OBSCURA") else {
        return;
    };
    let tmp = tempfile::tempdir().unwrap();
    let (port, moment_hits) = start_fixture_http().await;
    let base = format!("http://127.0.0.1:{port}");

    let mut cfg = DaemonConfig::obscura(exe, tmp.path());
    cfg.allow_private_network = true;
    let daemon = BrowserDaemon::new(cfg);

    // Pass 1: hit /moment reload trap, wait quietly with zero JS, read live
    // token, click button#go -> /final, and persist cookies on finish().
    let mut pass = daemon.open_pass("fixture.example", None).await.unwrap();
    assert_eq!(daemon.active_passes(), 1);
    pass.session()
        .call("Page.navigate", json!({ "url": format!("{base}/moment") }))
        .await
        .unwrap();

    // Poll the trapped selector via pure CDP DOM.* while waiting for clearance.
    let outcome = probe::wait_check_clear(
        pass.session_mut(),
        &format!("{base}/moment"),
        Duration::from_secs(5),
    )
    .await;
    assert_eq!(
        outcome,
        CheckOutcome::Cleared {
            url: format!("{base}/step1")
        }
    );
    assert_eq!(
        moment_hits.load(Ordering::Relaxed),
        1,
        "zero reloads on /moment"
    );

    tokio::time::sleep(Duration::from_millis(150)).await;
    let resp_id = probe::query_selector(pass.session(), "#resp")
        .await
        .unwrap()
        .expect("#resp exists");
    assert_eq!(
        probe::live_value(pass.session(), resp_id).await.unwrap(),
        "live-js-token"
    );

    let go_id = probe::query_selector(pass.session(), "button#go")
        .await
        .unwrap()
        .expect("button#go exists");
    probe::click_node(pass.session(), go_id).await.unwrap();
    let final_outcome = probe::wait_check_clear(
        pass.session_mut(),
        &format!("{base}/step1"),
        Duration::from_secs(3),
    )
    .await;
    assert_eq!(
        final_outcome,
        CheckOutcome::Cleared {
            url: format!("{base}/final")
        }
    );
    let dl_id = probe::query_selector(pass.session(), "a#dl")
        .await
        .unwrap()
        .expect("a#dl exists");
    let attrs = probe::attributes(pass.session(), dl_id).await.unwrap();
    assert_eq!(
        attrs.get("href").map(String::as_str),
        Some("https://files.example/archive.part1.rar")
    );

    let saved = pass.finish().await.unwrap();
    assert!(
        saved
            .iter()
            .any(|c| c.name == "cf_clearance" && c.value == "cleared_tok"),
        "saved cookies: {saved:?}"
    );
    assert_eq!(daemon.active_passes(), 0);

    // Pass 2: brand-new isolated context automatically restores cf_clearance!
    let pass2 = daemon.open_pass("fixture.example", None).await.unwrap();
    pass2
        .session()
        .call(
            "Page.navigate",
            json!({ "url": format!("{base}/echo-cookie") }),
        )
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;
    let p_id = probe::query_selector(pass2.session(), "#c")
        .await
        .unwrap()
        .expect("#c exists");
    let html = probe::outer_html(pass2.session(), p_id).await.unwrap();
    assert!(
        html.contains("cf_clearance=cleared_tok"),
        "expected restored cookie in {html}"
    );
    pass2.finish().await.unwrap();

    // Pass 3: high-level `pass_clearance` clears /moment -> /step1 and returns
    // Set-Cookie lines + User-Agent with zero JS during the check.
    let stop = std::sync::atomic::AtomicBool::new(false);
    let cleared = haul_cdp::pass_clearance(
        &daemon,
        "clearance.example",
        &format!("{base}/moment"),
        None,
        Duration::from_secs(5),
        &stop,
    )
    .await
    .unwrap()
    .expect("pass_clearance should return cf_clearance");
    assert!(
        cleared
            .0
            .iter()
            .any(|l| l.starts_with("cf_clearance=cleared_tok")),
        "expected Set-Cookie line: {:?}",
        cleared.0
    );
    assert!(cleared.1.is_some(), "expected navigator.userAgent");

    // Pass 4: pure-CDP link listing waits for delayed `data-url` injection and
    // skips `rel="sponsored"` links with zero JS probes.
    let seen_downloads = std::sync::Mutex::new(Vec::<String>::new());
    let seen_links = std::sync::Mutex::new(Vec::<String>::new());
    let allow_all = |_u: &str| true;
    let on_links = |found: &haul_cdp::PageLinks| {
        *seen_links.lock().unwrap() = found.links.clone();
        if found
            .downloads
            .iter()
            .any(|u| u == "https://files.example/late1")
        {
            *seen_downloads.lock().unwrap() = found.downloads.clone();
            true
        } else {
            false
        }
    };
    let listed = haul_cdp::pass_listing(
        &daemon,
        "listing.example",
        &format!("{base}/late-section"),
        None,
        Duration::from_secs(5),
        &stop,
        allow_all,
        &on_links,
    )
    .await
    .unwrap();
    assert_eq!(listed, haul_cdp::ListingOutcome::Listed);
    assert_eq!(
        *seen_downloads.lock().unwrap(),
        vec!["https://files.example/late1".to_string()]
    );
    assert!(
        seen_links
            .lock()
            .unwrap()
            .iter()
            .all(|u| !u.contains("ads.example")),
        "sponsored link must be skipped"
    );

    // Pass 5: multi-hop pure-CDP walk skips premium decoy, waits out disabled
    // button countdown, clicks "Continue", and extracts target link on hop 2.
    let walked = haul_cdp::pass_walk(
        &daemon,
        "walk.example",
        &format!("{base}/walk-start"),
        None,
        haul_cdp::WalkConfig {
            timeout: Duration::from_secs(8),
            press_interval: Duration::from_millis(400),
            settle_after_nav: Duration::from_millis(150),
            ..haul_cdp::WalkConfig::default()
        },
        &stop,
        |u: &str| !u.contains("ads.example"),
        &|u: &str| u.starts_with("https://files.example/"),
    )
    .await
    .unwrap();
    assert_eq!(
        walked,
        haul_cdp::WalkOutcome::LedTo(vec!["https://files.example/walked.rar".into()])
    );

    // Pass 6: pure-CDP walk clicks Download and catches main-frame attachment.
    let file_walk = haul_cdp::pass_walk(
        &daemon,
        "dl.example",
        &format!("{base}/walk-dl"),
        None,
        haul_cdp::WalkConfig {
            timeout: Duration::from_secs(8),
            press_interval: Duration::from_millis(400),
            settle_after_nav: Duration::from_millis(150),
            ..haul_cdp::WalkConfig::default()
        },
        &stop,
        |_u: &str| true,
        &|_u: &str| false,
    )
    .await
    .unwrap();
    match file_walk {
        haul_cdp::WalkOutcome::File { url, name, .. } => {
            assert!(url.ends_with("/get/archive.part1.rar"), "{url}");
            assert_eq!(name.as_deref(), Some("archive.part1.rar"));
        }
        other => panic!("expected WalkOutcome::File, got {other:?}"),
    }

    daemon.shutdown().await;
}

#[tokio::test]
async fn rich_fetch_handler_auto_dialogs_and_browser_download_routing() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let fetch_replies = Arc::new(std::sync::Mutex::new(Vec::<Value>::new()));
    let dialog_replies = Arc::new(std::sync::Mutex::new(Vec::<Value>::new()));
    let fetch_srv = Arc::clone(&fetch_replies);
    let dialog_srv = Arc::clone(&dialog_replies);

    tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let ws = tokio_tungstenite::accept_async(stream).await.unwrap();
        let (mut sink, mut stream) = ws.split();
        let mut next_sess = 1u64;

        while let Some(Ok(Message::Text(text))) = stream.next().await {
            let req: Value = serde_json::from_str(&text).unwrap();
            let id = req["id"].as_u64().unwrap();
            let method = req["method"].as_str().unwrap();
            let session_id = req
                .get("sessionId")
                .and_then(Value::as_str)
                .map(str::to_string);

            match method {
                "Target.attachToTarget" => {
                    let sid = format!("sess-{next_sess}");
                    next_sess += 1;
                    let reply = json!({ "id": id, "result": { "sessionId": sid } });
                    let _ = sink.send(Message::Text(reply.to_string().into())).await;
                }
                "Fetch.continueRequest" | "Fetch.failRequest" | "Fetch.fulfillRequest" => {
                    fetch_srv.lock().unwrap().push(req);
                    let reply = json!({ "id": id, "result": {} });
                    let _ = sink.send(Message::Text(reply.to_string().into())).await;
                }
                "Page.handleJavaScriptDialog" => {
                    dialog_srv.lock().unwrap().push(req);
                    let reply = json!({ "id": id, "result": {} });
                    let _ = sink.send(Message::Text(reply.to_string().into())).await;
                }
                "Page.navigate" => {
                    let sid = session_id.unwrap();
                    // Emit paused Document + Script requests, a JS dialog, a
                    // child frame attach, and two browser-level downloads (one
                    // for child frame of sess-1, one for main frame of sess-2).
                    let events = [
                        json!({
                            "method": "Fetch.requestPaused",
                            "sessionId": sid,
                            "params": {
                                "requestId": "req-ok",
                                "resourceType": "Document",
                                "request": { "url": "https://site.example/page" }
                            }
                        }),
                        json!({
                            "method": "Fetch.requestPaused",
                            "sessionId": sid,
                            "params": {
                                "requestId": "req-ad-nav",
                                "resourceType": "Document",
                                "request": { "url": "https://ads.example/pop" }
                            }
                        }),
                        json!({
                            "method": "Fetch.requestPaused",
                            "sessionId": sid,
                            "params": {
                                "requestId": "req-ad-js",
                                "resourceType": "Script",
                                "request": { "url": "https://ads.example/pop.js" }
                            }
                        }),
                        json!({
                            "method": "Page.javascriptDialogOpening",
                            "sessionId": sid,
                            "params": { "message": "Stay?", "type": "alert" }
                        }),
                        json!({
                            "method": "Page.frameAttached",
                            "sessionId": sid,
                            "params": { "frameId": "child-1", "parentFrameId": "t1" }
                        }),
                        // Browser-level download (no sessionId) targeting child frame of t1.
                        json!({
                            "method": "Browser.downloadWillBegin",
                            "params": {
                                "frameId": "child-1",
                                "url": "https://files.example/archive.part1.rar",
                                "suggestedFilename": "archive.part1.rar"
                            }
                        }),
                        // Browser-level download targeting t2's main frame.
                        json!({
                            "method": "Browser.downloadWillBegin",
                            "params": {
                                "frameId": "t2",
                                "url": "https://other.example/video.mkv",
                                "suggestedFilename": "video.mkv"
                            }
                        }),
                    ];
                    for ev in events {
                        let _ = sink.send(Message::Text(ev.to_string().into())).await;
                    }
                    let reply = json!({ "id": id, "result": {} });
                    let _ = sink.send(Message::Text(reply.to_string().into())).await;
                }
                _ => {
                    let reply = json!({ "id": id, "result": {} });
                    let _ = sink.send(Message::Text(reply.to_string().into())).await;
                }
            }
        }
    });

    let client = CdpClient::connect(&format!("ws://{addr}")).await.unwrap();
    let mut s1 = client.attach_target("t1").await.unwrap();
    let mut s2 = client.attach_target("t2").await.unwrap();
    assert_eq!(s1.target_id(), "t1");
    assert_eq!(s2.target_id(), "t2");

    s1.set_auto_dismiss_dialogs(true);
    s1.set_fetch_handler(|params| {
        let rtype = params["resourceType"].as_str().unwrap_or("Document");
        let url = params["request"]["url"].as_str().unwrap_or("");
        if rtype == "Script" {
            FetchAction::Fail("BlockedByClient")
        } else if url.contains("ads.example") {
            FetchAction::Fulfill {
                status: 204,
                content_type: None,
                cors: false,
                body: "",
            }
        } else {
            FetchAction::Continue
        }
    });

    s1.call(
        "Page.navigate",
        json!({ "url": "https://site.example/page" }),
    )
    .await
    .unwrap();

    // Collect events routed to s1 (dialog + child-1 download, NEVER t2's download).
    let mut s1_methods = Vec::new();
    let mut s1_dl = None;
    while let Some(ev) = s1.recv_event_timeout(Duration::from_millis(150)).await {
        if ev.method == "Browser.downloadWillBegin" {
            s1_dl = ev.params["url"].as_str().map(str::to_string);
        }
        s1_methods.push(ev.method);
    }
    assert!(
        s1_methods
            .iter()
            .any(|m| m == "Page.javascriptDialogOpening")
    );
    assert_eq!(
        s1_dl.as_deref(),
        Some("https://files.example/archive.part1.rar")
    );

    // s2 receives ONLY its own download event (zero cross-talk from s1).
    let s2_ev = s2
        .recv_event_timeout(Duration::from_millis(150))
        .await
        .expect("s2 should receive its own download");
    assert_eq!(s2_ev.method, "Browser.downloadWillBegin");
    assert_eq!(
        s2_ev.params["url"].as_str(),
        Some("https://other.example/video.mkv")
    );

    // Reader task answered all 3 Fetch pauses + auto-dismissed the dialog.
    let fetches = fetch_replies.lock().unwrap().clone();
    assert_eq!(fetches.len(), 3, "{fetches:?}");
    assert_eq!(fetches[0]["method"], "Fetch.continueRequest");
    assert_eq!(fetches[1]["method"], "Fetch.fulfillRequest");
    assert_eq!(fetches[1]["params"]["responseCode"], 204);
    assert_eq!(fetches[2]["method"], "Fetch.failRequest");
    assert_eq!(fetches[2]["params"]["errorReason"], "BlockedByClient");

    let dialogs = dialog_replies.lock().unwrap().clone();
    assert_eq!(dialogs.len(), 1);
    assert_eq!(dialogs[0]["params"]["accept"], true);
}

#[tokio::test]
async fn checkbox_gate_probe_isolated_world_and_user_agent() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let mode = Arc::new(AtomicUsize::new(0)); // 0=checkbox, 1=puzzle, 2=answered
    let mode_srv = Arc::clone(&mode);
    let world_calls = Arc::new(AtomicUsize::new(0));
    let world_srv = Arc::clone(&world_calls);
    let eval_calls = Arc::new(AtomicUsize::new(0));
    let eval_srv = Arc::clone(&eval_calls);

    tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let ws = tokio_tungstenite::accept_async(stream).await.unwrap();
        let (mut sink, mut stream) = ws.split();
        let mut stale_once = true;

        while let Some(Ok(Message::Text(text))) = stream.next().await {
            let req: Value = serde_json::from_str(&text).unwrap();
            let id = req["id"].as_u64().unwrap();
            let method = req["method"].as_str().unwrap();

            let reply = match method {
                "Target.attachToTarget" => json!({ "id": id, "result": { "sessionId": "s1" } }),
                "Browser.getVersion" => {
                    json!({ "id": id, "result": { "userAgent": "HaulTestBrowser/1.0" } })
                }
                "DOM.getDocument" => json!({ "id": id, "result": { "root": { "nodeId": 1 } } }),
                "DOM.querySelector" => {
                    let sel = req["params"]["selector"].as_str().unwrap_or("");
                    let nid = if sel.contains("g-recaptcha-response") {
                        10
                    } else if sel.contains(".g-recaptcha") {
                        20
                    } else if sel.contains("checkbox") {
                        30
                    } else {
                        0
                    };
                    json!({ "id": id, "result": { "nodeId": nid } })
                }
                "DOM.querySelectorAll" => json!({ "id": id, "result": { "nodeIds": [] } }),
                "DOM.scrollIntoViewIfNeeded" => json!({ "id": id, "result": {} }),
                "DOM.resolveNode" => {
                    json!({ "id": id, "result": { "object": { "objectId": "o1" } } })
                }
                "Runtime.callFunctionOn" => {
                    let val = if mode_srv.load(Ordering::Relaxed) == 2 {
                        "solved-token"
                    } else {
                        ""
                    };
                    json!({ "id": id, "result": { "result": { "value": val } } })
                }
                "DOM.getBoxModel" => {
                    let nid = req["params"]["nodeId"].as_i64().unwrap_or(0);
                    let m = mode_srv.load(Ordering::Relaxed);
                    let (w, h, x, y) = if nid == 20 && m == 1 {
                        (480.0, 480.0, 10.0, 10.0)
                    } else if nid == 30 {
                        (24.0, 24.0, 30.0, 50.0)
                    } else {
                        (300.0, 76.0, 20.0, 40.0)
                    };
                    json!({
                        "id": id,
                        "result": {
                            "model": { "width": w, "height": h, "border": [x, y, x + w, y, x + w, y + h, x, y + h] }
                        }
                    })
                }
                "Page.createIsolatedWorld" => {
                    let wid = world_srv.fetch_add(1, Ordering::Relaxed) as i64 + 100;
                    json!({ "id": id, "result": { "executionContextId": wid } })
                }
                "Runtime.evaluate" => {
                    eval_srv.fetch_add(1, Ordering::Relaxed);
                    if req["params"]["contextId"].as_i64() == Some(100) && stale_once {
                        stale_once = false;
                        json!({ "id": id, "error": { "code": -32000, "message": "Cannot find context" } })
                    } else {
                        json!({ "id": id, "result": { "result": { "value": "ok-from-world" } } })
                    }
                }
                _ => json!({ "id": id, "result": {} }),
            };
            let _ = sink.send(Message::Text(reply.to_string().into())).await;
        }
    });

    let client = CdpClient::connect(&format!("ws://{addr}")).await.unwrap();
    let mut sess = client.attach_target("t1").await.unwrap();

    // Pure-CDP userAgent + checkbox gate probe: zero Runtime.evaluate calls.
    assert_eq!(
        probe::user_agent(&sess).await.as_deref(),
        Some("HaulTestBrowser/1.0")
    );
    assert_eq!(
        probe::checkbox_gate_probe(&sess).await.unwrap(),
        CheckboxGateState::Checkbox { x: 42.0, y: 62.0 }
    );
    mode.store(1, Ordering::Relaxed);
    assert_eq!(
        probe::checkbox_gate_probe(&sess).await.unwrap(),
        CheckboxGateState::Puzzle
    );
    mode.store(2, Ordering::Relaxed);
    assert_eq!(
        probe::checkbox_gate_probe(&sess).await.unwrap(),
        CheckboxGateState::NoneOrAnswered
    );
    assert_eq!(eval_calls.load(Ordering::Relaxed), 0);

    // evaluate_apart recreates its isolated world automatically on stale context.
    let val = sess.evaluate_apart("1+1").await.unwrap();
    assert_eq!(val, Value::String("ok-from-world".into()));
    assert_eq!(world_calls.load(Ordering::Relaxed), 2);
}

#[tokio::test]
async fn obscura_fallback_cache_and_concurrent_cookie_saves() {
    let cache = FallbackCache::new();
    assert!(!cache.should_skip("site.example"));
    assert!(cache.mark("Site.Example"));
    assert!(!cache.mark("site.example"));
    assert!(cache.should_skip("SITE.EXAMPLE"));
    assert_eq!(cache.len(), 1);
    cache.clear();
    assert!(cache.is_empty());

    // Concurrent CookieJar::save calls for the same site must not collide on temp files.
    let dir = tempfile::tempdir().unwrap();
    let jar = CookieJar::new(dir.path());
    let mut tasks = Vec::new();
    for i in 0..16u32 {
        let jar = jar.clone();
        tasks.push(tokio::spawn(async move {
            let cookie = StoredCookie {
                name: format!("c{i}"),
                value: format!("v{i}"),
                domain: "site.example".into(),
                path: "/".into(),
                expires: -1.0,
                http_only: false,
                secure: false,
                same_site: None,
            };
            jar.save("site.example", &[cookie]).unwrap();
        }));
    }
    for task in tasks {
        task.await.unwrap();
    }
    assert_eq!(jar.load("site.example").len(), 1);
}

#[test]
fn high_level_pass_futures_are_send() {
    fn assert_send<T: Send>(_: &T) {}

    let daemon = BrowserDaemon::new(DaemonConfig::obscura("/nonexistent", "/tmp"));
    let stop = std::sync::atomic::AtomicBool::new(false);
    let f1 = haul_cdp::pass_clearance(
        &daemon,
        "site.example",
        "https://site.example",
        None,
        Duration::from_secs(1),
        &stop,
    );
    assert_send(&f1);

    let on_links = |_links: &haul_cdp::PageLinks| false;
    let f2 = haul_cdp::pass_listing(
        &daemon,
        "site.example",
        "https://site.example",
        None,
        Duration::from_secs(1),
        &stop,
        |_| true,
        &on_links,
    );
    assert_send(&f2);

    let is_target = |_u: &str| false;
    let f3 = haul_cdp::pass_walk(
        &daemon,
        "site.example",
        "https://site.example",
        None,
        haul_cdp::WalkConfig::default(),
        &stop,
        |_| true,
        &is_target,
    );
    assert_send(&f3);
}

#[tokio::test]
async fn chromium_daemon_live_pass_and_cookie_persistence() {
    let Ok(exe) = std::env::var("HAUL_CHROMIUM") else {
        return;
    };
    let exe_path = std::path::PathBuf::from(exe);
    assert!(
        exe_path.is_file(),
        "HAUL_CHROMIUM not found: {}",
        exe_path.display()
    );

    // Local HTTP fixture that sets a clearance cookie on first visit and echoes cookies on /check.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                break;
            };
            tokio::spawn(async move {
                use tokio::io::{AsyncReadExt, AsyncWriteExt};
                let mut buf = [0u8; 4096];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let first_line = req.lines().next().unwrap_or("");
                let resp = if first_line.starts_with("GET /set ") {
                    let body = "<html><head><title>Set</title></head><body>ok</body></html>";
                    format!(
                        "HTTP/1.1 200 OK\r\nSet-Cookie: cf_clearance=tok_live_123; Path=/\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    )
                } else {
                    let has_cookie = req.lines().any(|l| {
                        l.to_ascii_lowercase().starts_with("cookie:")
                            && l.contains("cf_clearance=tok_live_123")
                    });
                    let body = if has_cookie {
                        "<html><head><title>Cleared</title></head><body><div id='ok'>yes</div></body></html>"
                    } else {
                        "<html><head><title>Missing</title></head><body>no</body></html>"
                    };
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    )
                };
                let _ = sock.write_all(resp.as_bytes()).await;
            });
        }
    });

    let dir = tempfile::tempdir().unwrap();
    let mut cfg = DaemonConfig::chromium(
        &exe_path,
        dir.path().join("cookies"),
        dir.path().join("profile"),
    );
    cfg.headless = false;
    let daemon = BrowserDaemon::new(cfg);

    // Pass 1: obtain cookie and persist via PassContext::finish().
    let ctx1 = daemon
        .open_pass("127.0.0.1", None)
        .await
        .expect("open pass 1");
    let pid1 = daemon.pid().expect("daemon pid");
    ctx1.session()
        .call(
            "Page.navigate",
            json!({ "url": format!("http://127.0.0.1:{port}/set") }),
        )
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(probe::has_clearance_cookie(ctx1.session()).await.unwrap());
    let saved = ctx1.finish().await.unwrap();
    assert!(
        saved
            .iter()
            .any(|c| c.name == "cf_clearance" && c.value == "tok_live_123")
    );

    // Pass 2: reuse the same daemon PID, restore cookie into a fresh isolated context.
    let ctx2 = daemon
        .open_pass("127.0.0.1", None)
        .await
        .expect("open pass 2");
    assert_eq!(daemon.pid(), Some(pid1), "must reuse single shared daemon");
    ctx2.session()
        .call(
            "Page.navigate",
            json!({ "url": format!("http://127.0.0.1:{port}/check") }),
        )
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(500)).await;
    let ok_node = probe::query_selector(ctx2.session(), "#ok").await.unwrap();
    assert!(
        ok_node.is_some(),
        "persisted cookie was not sent in fresh browser context"
    );
    let _ = ctx2.finish().await;

    daemon.shutdown().await;
    assert!(!daemon.is_running());
    server.abort();
}

#[tokio::test]
async fn chromium_checkbox_gate_probe_clicks_inner_checkbox_and_detects_puzzle() {
    let Ok(exe) = std::env::var("HAUL_CHROMIUM") else {
        return;
    };
    let exe_path = std::path::PathBuf::from(exe);
    assert!(
        exe_path.is_file(),
        "HAUL_CHROMIUM not found: {}",
        exe_path.display()
    );

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                break;
            };
            tokio::spawn(async move {
                use tokio::io::{AsyncReadExt, AsyncWriteExt};
                let mut buf = [0u8; 4096];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let first_line = req.lines().next().unwrap_or("");
                let body = if first_line.starts_with("GET /checkbox ") {
                    r#"<html><head><title>archive.part1.rar</title></head><body><h1>archive.part1.rar</h1><p style="height:400px"></p>
<div class="h-captcha" style="width:300px;height:76px;background:#eee"><span id="box" role="checkbox" style="display:inline-block;width:24px;height:24px;background:#fff;border:1px solid #888"></span> I'm not a robot</div>
<textarea hidden name="h-captcha-response"></textarea>
<script>
document.getElementById('box').addEventListener('click', () => {
  document.querySelector('[name=h-captcha-response]').value = 'made-up-answer';
});
</script></body></html>"#
                } else {
                    r#"<html><head><title>archive.part1.rar</title></head><body><h1>archive.part1.rar</h1><p style="height:400px"></p>
<div class="h-captcha" id="widget" style="width:300px;height:76px;background:#eee"><span id="box" role="checkbox" style="display:inline-block;width:24px;height:24px;background:#fff;border:1px solid #888"></span> I'm not a robot</div>
<textarea hidden name="h-captcha-response"></textarea>
<script>
document.getElementById('box').addEventListener('click', () => {
  document.getElementById('widget').style.cssText = 'width:480px;height:480px;background:#222';
});
</script></body></html>"#
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            });
        }
    });

    let dir = tempfile::tempdir().unwrap();
    let cfg = DaemonConfig::chromium(
        &exe_path,
        dir.path().join("cookies"),
        dir.path().join("profile"),
    );
    let daemon = BrowserDaemon::new(cfg);

    let ctx1 = daemon.open_pass("127.0.0.1", None).await.unwrap();
    ctx1.session()
        .call(
            "Page.navigate",
            json!({ "url": format!("http://127.0.0.1:{port}/checkbox") }),
        )
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(400)).await;
    let CheckboxGateState::Checkbox { x, y } =
        probe::checkbox_gate_probe(ctx1.session()).await.unwrap()
    else {
        panic!("expected Checkbox state on /checkbox");
    };
    probe::click_at(ctx1.session(), x, y).await.unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(
        probe::checkbox_gate_probe(ctx1.session()).await.unwrap(),
        CheckboxGateState::NoneOrAnswered
    );
    let _ = ctx1.finish().await;

    let ctx2 = daemon.open_pass("127.0.0.1", None).await.unwrap();
    ctx2.session()
        .call(
            "Page.navigate",
            json!({ "url": format!("http://127.0.0.1:{port}/puzzle") }),
        )
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(400)).await;
    let CheckboxGateState::Checkbox { x, y } =
        probe::checkbox_gate_probe(ctx2.session()).await.unwrap()
    else {
        panic!("expected Checkbox state on /puzzle");
    };
    probe::click_at(ctx2.session(), x, y).await.unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(
        probe::checkbox_gate_probe(ctx2.session()).await.unwrap(),
        CheckboxGateState::Puzzle
    );
    let _ = ctx2.finish().await;

    daemon.shutdown().await;
    server.abort();
}

#[tokio::test]
async fn closed_pass_delayed_download_never_routes_to_other_session() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let ws = tokio_tungstenite::accept_async(stream).await.unwrap();
        let (mut sink, mut stream) = ws.split();
        let mut next_sess = 1u64;

        while let Some(Ok(Message::Text(text))) = stream.next().await {
            let req: Value = serde_json::from_str(&text).unwrap();
            let id = req["id"].as_u64().unwrap();
            let method = req["method"].as_str().unwrap();

            match method {
                "Target.attachToTarget" => {
                    let sid = format!("sess-{next_sess}");
                    next_sess += 1;
                    let reply = json!({ "id": id, "result": { "sessionId": sid } });
                    let _ = sink.send(Message::Text(reply.to_string().into())).await;
                }
                "Test.emitEvents" => {
                    // 1. Delayed download from closed pass A (frame t1) + unknown frame:
                    //    MUST NOT route to remaining pass B!
                    // 2. Popup target created inside ctx-2 triggers a download:
                    //    MUST route to pass B via target -> browserContextId -> session!
                    // 3. Browser.downloadProgress for that guid MUST route to pass B!
                    let events = [
                        json!({
                            "method": "Browser.downloadWillBegin",
                            "params": {
                                "frameId": "t1",
                                "guid": "dl-stale-a",
                                "url": "https://a.example/archive.part1.rar",
                                "suggestedFilename": "archive.part1.rar"
                            }
                        }),
                        json!({
                            "method": "Browser.downloadWillBegin",
                            "params": {
                                "frameId": "unknown-frame",
                                "guid": "dl-unknown",
                                "url": "https://unknown.example/file.bin",
                                "suggestedFilename": "file.bin"
                            }
                        }),
                        json!({
                            "method": "Target.targetCreated",
                            "params": {
                                "targetInfo": {
                                    "targetId": "popup-b",
                                    "type": "page",
                                    "url": "https://b.example/pop",
                                    "browserContextId": "ctx-2"
                                }
                            }
                        }),
                        json!({
                            "method": "Browser.downloadWillBegin",
                            "params": {
                                "frameId": "popup-b",
                                "guid": "dl-b-popup",
                                "url": "https://b.example/video.mkv",
                                "suggestedFilename": "video.mkv"
                            }
                        }),
                        json!({
                            "method": "Browser.downloadProgress",
                            "params": {
                                "guid": "dl-b-popup",
                                "state": "completed"
                            }
                        }),
                        json!({
                            "method": "Browser.downloadProgress",
                            "params": {
                                "guid": "dl-stale-a",
                                "state": "completed"
                            }
                        }),
                    ];
                    for ev in events {
                        let _ = sink.send(Message::Text(ev.to_string().into())).await;
                    }
                    let reply = json!({ "id": id, "result": {} });
                    let _ = sink.send(Message::Text(reply.to_string().into())).await;
                }
                _ => {
                    let reply = json!({ "id": id, "result": {} });
                    let _ = sink.send(Message::Text(reply.to_string().into())).await;
                }
            }
        }
    });

    let client = CdpClient::connect(&format!("ws://{addr}")).await.unwrap();
    let s1 = client
        .attach_target_in_context("t1", Some("ctx-1"))
        .await
        .unwrap();
    let mut s2 = client
        .attach_target_in_context("t2", Some("ctx-2"))
        .await
        .unwrap();

    // Pass A closes while Pass B remains the sole active session.
    drop(s1);

    client.call("Test.emitEvents", json!({})).await.unwrap();

    let mut received = Vec::new();
    while let Some(ev) = s2.recv_event_timeout(Duration::from_millis(150)).await {
        received.push(ev);
    }

    assert_eq!(
        received.len(),
        2,
        "s2 must receive ONLY its own popup download + progress, never stale pass A downloads: {received:?}"
    );
    assert_eq!(received[0].method, "Browser.downloadWillBegin");
    assert_eq!(
        received[0].params["url"].as_str(),
        Some("https://b.example/video.mkv")
    );
    assert_eq!(received[1].method, "Browser.downloadProgress");
    assert_eq!(received[1].params["guid"].as_str(), Some("dl-b-popup"));
}

#[tokio::test]
async fn cookie_capture_persists_empty_deletion_and_preserves_on_failure() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    // 0 = returns 1 cookie for host.example + 1 third-party ad cookie
    // 1 = returns empty [] (cookie deleted)
    // 2 = returns CDP error (capture failed)
    let mode = Arc::new(AtomicUsize::new(0));
    let mode_srv = Arc::clone(&mode);

    tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let ws = tokio_tungstenite::accept_async(stream).await.unwrap();
        let (mut sink, mut stream) = ws.split();

        while let Some(Ok(Message::Text(text))) = stream.next().await {
            let req: Value = serde_json::from_str(&text).unwrap();
            let id = req["id"].as_u64().unwrap();
            let method = req["method"].as_str().unwrap();

            let reply = match method {
                "Target.attachToTarget" => json!({ "id": id, "result": { "sessionId": "s1" } }),
                "Storage.getCookies" | "Network.getAllCookies" | "Network.getCookies" => {
                    match mode_srv.load(Ordering::Relaxed) {
                        0 => json!({
                            "id": id,
                            "result": {
                                "cookies": [
                                    { "name": "sid", "value": "tok1", "domain": ".host.example", "path": "/" },
                                    { "name": "ad_id", "value": "trk9", "domain": ".ads.example", "path": "/" }
                                ]
                            }
                        }),
                        1 => json!({ "id": id, "result": { "cookies": [] } }),
                        _ => {
                            json!({ "id": id, "error": { "code": -32000, "message": "capture failed" } })
                        }
                    }
                }
                _ => json!({ "id": id, "result": {} }),
            };
            let _ = sink.send(Message::Text(reply.to_string().into())).await;
        }
    });

    let dir = tempfile::tempdir().unwrap();
    let jar = CookieJar::new(dir.path());
    let client = CdpClient::connect(&format!("ws://{addr}")).await.unwrap();
    let session = client
        .attach_target_in_context("t1", Some("ctx-1"))
        .await
        .unwrap();

    // Pass 1: cookie set -> persisted (third-party ad cookie reconciled out).
    let captured = jar.capture_from(&session, "host.example").await.unwrap();
    assert_eq!(captured.len(), 2);
    let loaded = jar.load("host.example");
    assert_eq!(loaded.len(), 1);
    assert_eq!(loaded[0].name, "sid");

    // Pass 2: cookie deleted -> successful empty capture clears persisted file.
    mode.store(1, Ordering::Relaxed);
    let captured_empty = jar.capture_from(&session, "host.example").await.unwrap();
    assert!(captured_empty.is_empty());
    assert!(
        jar.load("host.example").is_empty(),
        "deleted cookie must stay deleted in fresh context"
    );

    // Pass 3: set again, then simulate failed capture -> existing file preserved.
    mode.store(0, Ordering::Relaxed);
    jar.capture_from(&session, "host.example").await.unwrap();
    assert_eq!(jar.load("host.example").len(), 1);

    mode.store(2, Ordering::Relaxed);
    assert!(jar.capture_from(&session, "host.example").await.is_err());
    assert_eq!(
        jar.load("host.example").len(),
        1,
        "failed capture must not wipe persisted cookies"
    );
}

#[tokio::test]
async fn target_registry_tracks_lifecycle_and_coalesces_queries() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let get_targets_calls = Arc::new(AtomicUsize::new(0));
    let get_targets_srv = Arc::clone(&get_targets_calls);

    tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let ws = tokio_tungstenite::accept_async(stream).await.unwrap();
        let (mut sink, mut stream) = ws.split();

        while let Some(Ok(Message::Text(text))) = stream.next().await {
            let req: Value = serde_json::from_str(&text).unwrap();
            let id = req["id"].as_u64().unwrap();
            let method = req["method"].as_str().unwrap();

            match method {
                "Target.getTargets" => {
                    get_targets_srv.fetch_add(1, Ordering::Relaxed);
                    // Simulate slight delay so concurrent callers hit single-flight lock.
                    tokio::time::sleep(Duration::from_millis(30)).await;
                    let reply = json!({
                        "id": id,
                        "result": {
                            "targetInfos": [
                                { "targetId": "T1", "type": "page", "url": "https://one.example", "browserContextId": "ctx-1" },
                                { "targetId": "T2", "type": "page", "url": "https://two.example", "browserContextId": "ctx-2" }
                            ]
                        }
                    });
                    let _ = sink.send(Message::Text(reply.to_string().into())).await;
                }
                "Target.setDiscoverTargets" => {
                    let reply = json!({ "id": id, "result": {} });
                    let _ = sink.send(Message::Text(reply.to_string().into())).await;
                }
                "Test.popup" => {
                    let ev = json!({
                        "method": "Target.targetCreated",
                        "params": {
                            "targetInfo": {
                                "targetId": "POP1",
                                "type": "page",
                                "url": "https://ads.example/pop",
                                "browserContextId": "ctx-1"
                            }
                        }
                    });
                    let _ = sink.send(Message::Text(ev.to_string().into())).await;
                    let reply = json!({ "id": id, "result": {} });
                    let _ = sink.send(Message::Text(reply.to_string().into())).await;
                }
                _ => {
                    let reply = json!({ "id": id, "result": {} });
                    let _ = sink.send(Message::Text(reply.to_string().into())).await;
                }
            }
        }
    });

    let client = CdpClient::connect(&format!("ws://{addr}")).await.unwrap();

    // Without discovery enabled, 6 concurrent callers coalesce into 1 Target.getTargets RPC.
    let mut joins = Vec::new();
    for _ in 0..6 {
        let c = client.clone();
        joins.push(tokio::spawn(async move {
            c.context_pages_fresh("ctx-1", "T1", Duration::from_secs(5))
                .await
                .unwrap()
        }));
    }
    for j in joins {
        let (pages, url) = j.await.unwrap();
        assert_eq!(pages, vec!["T1".to_string()]);
        assert_eq!(url.as_deref(), Some("https://one.example"));
    }
    assert_eq!(
        get_targets_calls.load(Ordering::Relaxed),
        1,
        "six concurrent passes must share one Target.getTargets call"
    );

    // Enable target discovery: lifecycle events update the registry with 0 extra RPCs.
    client.enable_target_discovery().await.unwrap();
    let calls_after_seed = get_targets_calls.load(Ordering::Relaxed);
    client.call("Test.popup", json!({})).await.unwrap();
    let (mut pages, _) = client
        .context_pages_fresh("ctx-1", "T1", Duration::from_secs(30))
        .await
        .unwrap();
    pages.sort();
    assert_eq!(pages, vec!["POP1".to_string(), "T1".to_string()]);
    assert_eq!(
        get_targets_calls.load(Ordering::Relaxed),
        calls_after_seed,
        "target discovery must avoid Target.getTargets polling"
    );
}

#[tokio::test]
async fn event_interest_filters_noisy_telemetry() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let ws = tokio_tungstenite::accept_async(stream).await.unwrap();
        let (mut sink, mut stream) = ws.split();

        while let Some(Ok(Message::Text(text))) = stream.next().await {
            let req: Value = serde_json::from_str(&text).unwrap();
            let id = req["id"].as_u64().unwrap();
            let method = req["method"].as_str().unwrap();

            if method == "Target.attachToTarget" {
                let reply = json!({ "id": id, "result": { "sessionId": "s1" } });
                let _ = sink.send(Message::Text(reply.to_string().into())).await;
            } else if method == "Test.pressure" {
                for i in 0..1024 {
                    let event = json!({"sessionId":"s1","method":"Network.responseReceived","params":{"requestId":i}});
                    sink.send(Message::Text(event.to_string().into()))
                        .await
                        .unwrap();
                }
                for event in [
                    json!({"sessionId":"s1","method":"Page.frameNavigated","params":{"frame":{"id":"t1"}}}),
                    json!({"sessionId":"s1","method":"Page.loadEventFired","params":{}}),
                    json!({"method":"Browser.downloadWillBegin","params":{"frameId":"t1","guid":"file1","url":"https://site.example/file.bin"}}),
                    json!({"sessionId":"s1","method":"Browser.downloadProgress","params":{"guid":"file1","state":"completed"}}),
                    json!({"method":"Browser.downloadProgress","params":{"guid":"file1","state":"inProgress"}}),
                    json!({"id":id,"result":{}}),
                ] {
                    sink.send(Message::Text(event.to_string().into()))
                        .await
                        .unwrap();
                }
            } else if method == "Test.downloads" {
                // More files than any page starts, after a page that asked
                // for more than fits and then moved on more than fits.
                for i in 0..600 {
                    let event = json!({"sessionId":"s1","method":"Network.responseReceived","params":{"requestId":i}});
                    sink.send(Message::Text(event.to_string().into()))
                        .await
                        .unwrap();
                }
                for _ in 0..1100 {
                    let event =
                        json!({"sessionId":"s1","method":"Page.loadEventFired","params":{}});
                    sink.send(Message::Text(event.to_string().into()))
                        .await
                        .unwrap();
                }
                for i in 0..500 {
                    let event = json!({"method":"Browser.downloadWillBegin","params":{"frameId":"t1","guid":format!("f{i}"),"url":"https://site.example/file.bin"}});
                    sink.send(Message::Text(event.to_string().into()))
                        .await
                        .unwrap();
                }
                sink.send(Message::Text(
                    json!({"id":id,"result":{}}).to_string().into(),
                ))
                .await
                .unwrap();
            } else if method == "Test.detach" {
                for event in [
                    json!({"sessionId":"s1","method":"Page.frameAttached","params":{"frameId":"child"}}),
                    json!({"sessionId":"s1","method":"Page.frameDetached","params":{"frameId":"child"}}),
                    json!({"method":"Browser.downloadWillBegin","params":{"frameId":"child","guid":"late"}}),
                    json!({"sessionId":"closed","method":"Page.frameNavigated","params":{"frame":{"id":"t1"}}}),
                    json!({"method":"Browser.downloadWillBegin","params":{"frameId":"t1","guid":"live"}}),
                    json!({"id":id,"result":{}}),
                ] {
                    sink.send(Message::Text(event.to_string().into()))
                        .await
                        .unwrap();
                }
            } else if method == "Test.flood" {
                for i in 0..200 {
                    let noisy = json!({
                        "method": "Network.dataReceived",
                        "sessionId": "s1",
                        "params": { "requestId": format!("r{i}"), "dataLength": 1024 }
                    });
                    let _ = sink.send(Message::Text(noisy.to_string().into())).await;
                }
                let nav = json!({
                    "method": "Page.frameNavigated",
                    "sessionId": "s1",
                    "params": { "frame": { "id": "t1", "url": "https://site.example/done" } }
                });
                let _ = sink.send(Message::Text(nav.to_string().into())).await;
                let reply = json!({ "id": id, "result": {} });
                let _ = sink.send(Message::Text(reply.to_string().into())).await;
            }
        }
    });

    let client = CdpClient::connect(&format!("ws://{addr}")).await.unwrap();
    let mut sess = client.attach_target("t1").await.unwrap();
    sess.set_event_interest(EventInterest::NavigationAndDownloads);

    sess.call("Test.flood", json!({})).await.unwrap();
    let ev = sess
        .recv_event_timeout(Duration::from_millis(200))
        .await
        .expect("Page.frameNavigated must be delivered");
    assert_eq!(ev.method, "Page.frameNavigated");
    assert!(
        sess.try_recv_event().is_none(),
        "noisy Network.dataReceived events must be dropped at reader task"
    );
    sess.call("Test.detach", json!({})).await.unwrap();
    assert_eq!(sess.try_recv_event().unwrap().method, "Page.frameAttached");
    assert_eq!(sess.try_recv_event().unwrap().method, "Page.frameDetached");
    assert_eq!(sess.try_recv_event().unwrap().params["guid"], "live");
    assert_eq!(sess.buffered_events(), 0);
    assert_eq!(sess.dropped_events(), 0);

    // A reply after the flood is a barrier: the reader cannot depend on
    // the session draining events to complete a command.
    sess.set_event_interest(EventInterest::NavigationNetworkAndDownloads);
    sess.call("Test.pressure", json!({})).await.unwrap();
    assert_eq!(sess.dropped_events(), 512);
    assert_eq!(sess.dropped_page_events(), 0);
    assert_eq!(sess.buffered_events(), 516);
    for i in 0..512 {
        assert_eq!(sess.try_recv_event().unwrap().params["requestId"], i);
    }
    for method in [
        "Page.frameNavigated",
        "Page.loadEventFired",
        "Browser.downloadWillBegin",
        "Browser.downloadProgress",
    ] {
        assert_eq!(sess.try_recv_event().unwrap().method, method);
    }
    assert_eq!(
        sess.buffered_events(),
        0,
        "late progress must not survive completion"
    );

    // What a page did is told apart from what it asked for, and neither
    // takes the room kept for its files.
    sess.call("Test.downloads", json!({})).await.unwrap();
    assert_eq!(sess.dropped_events(), 512 + 88 + 76);
    assert_eq!(sess.dropped_page_events(), 76);
    let mut files = 0;
    while let Some(event) = sess.try_recv_event() {
        files += usize::from(event.method == "Browser.downloadWillBegin");
    }
    assert_eq!(files, 500);
}

#[tokio::test]
async fn cancel_signal_aborts_open_pass_before_launch() {
    let dir = tempfile::tempdir().unwrap();
    let daemon = BrowserDaemon::new(DaemonConfig::obscura(
        dir.path().join("nonexistent-obscura"),
        dir.path().join("cookies"),
    ));
    let cancel = CancelSignal::new();
    cancel.cancel();

    let err = daemon
        .open_pass_cancellable("site.example", None, Some(&cancel))
        .await
        .err()
        .expect("cancelled open_pass must return Err");
    assert_eq!(err, OpenError::Cancelled);
    assert_eq!(daemon.active_passes(), 0);
}

#[tokio::test]
async fn chromium_deleted_cookie_stays_deleted_and_bg_fetch_not_a_download() {
    let Ok(exe) = std::env::var("HAUL_CHROMIUM") else {
        return;
    };
    let exe_path = std::path::PathBuf::from(exe);
    assert!(
        exe_path.is_file(),
        "HAUL_CHROMIUM not found: {}",
        exe_path.display()
    );

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                break;
            };
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let path = req
                    .lines()
                    .next()
                    .and_then(|l| l.split_whitespace().nth(1))
                    .unwrap_or("/");
                let resp = match path {
                    "/set" => {
                        let body = "<html><body>set</body></html>";
                        format!(
                            "HTTP/1.1 200 OK\r\nSet-Cookie: sess=tok1; Path=/\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            body
                        )
                    }
                    "/clear" => {
                        let body = "<html><body>cleared</body></html>";
                        format!(
                            "HTTP/1.1 200 OK\r\nSet-Cookie: sess=; Path=/; Max-Age=0\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            body
                        )
                    }
                    "/bg-page" => {
                        let body = r#"<!doctype html><html><body><p>Page</p><script>fetch('/asset.bin').then(r => r.arrayBuffer());</script></body></html>"#;
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            body
                        )
                    }
                    "/asset.bin" => {
                        let body = "BINARY_BACKGROUND_ASSET";
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            body
                        )
                    }
                    _ => {
                        let has = req.lines().any(|l| {
                            l.to_ascii_lowercase().starts_with("cookie:") && l.contains("sess=tok1")
                        });
                        let body = if has {
                            "<html><div id='present'>yes</div></html>"
                        } else {
                            "<html><div id='absent'>no</div></html>"
                        };
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            body
                        )
                    }
                };
                let _ = sock.write_all(resp.as_bytes()).await;
            });
        }
    });

    let dir = tempfile::tempdir().unwrap();
    let cfg = DaemonConfig::chromium(
        &exe_path,
        dir.path().join("cookies"),
        dir.path().join("profile"),
    );
    let daemon = BrowserDaemon::new(cfg);

    // 1. Set cookie -> 1 persisted.
    let c1 = daemon.open_pass("127.0.0.1", None).await.unwrap();
    c1.session()
        .call(
            "Page.navigate",
            json!({ "url": format!("http://127.0.0.1:{port}/set") }),
        )
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    let saved1 = c1.finish().await.unwrap();
    assert_eq!(saved1.len(), 1);

    // 2. Delete cookie -> 0 persisted.
    let c2 = daemon.open_pass("127.0.0.1", None).await.unwrap();
    c2.session()
        .call(
            "Page.navigate",
            json!({ "url": format!("http://127.0.0.1:{port}/clear") }),
        )
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    let saved2 = c2.finish().await.unwrap();
    assert!(
        saved2.is_empty(),
        "expected 0 cookies after delete: {saved2:?}"
    );

    // 3. Fresh context -> deleted cookie MUST NOT come back.
    let c3 = daemon.open_pass("127.0.0.1", None).await.unwrap();
    c3.session()
        .call(
            "Page.navigate",
            json!({ "url": format!("http://127.0.0.1:{port}/check") }),
        )
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(
        probe::query_selector(c3.session(), "#absent")
            .await
            .unwrap()
            .is_some(),
        "deleted cookie was restored in fresh browser context"
    );
    let _ = c3.finish().await;

    // 4. Background fetch('/asset.bin') must NOT cause pass_walk to return File.
    let stop = std::sync::atomic::AtomicBool::new(false);
    let outcome = haul_cdp::pass_walk(
        &daemon,
        "127.0.0.1",
        &format!("http://127.0.0.1:{port}/bg-page"),
        None,
        haul_cdp::WalkConfig {
            timeout: Duration::from_secs(2),
            idle_timeout: Duration::from_millis(600),
            ..haul_cdp::WalkConfig::default()
        },
        &stop,
        |_| true,
        &|_| false,
    )
    .await
    .unwrap();
    assert!(
        !matches!(outcome, haul_cdp::WalkOutcome::File { .. }),
        "background asset.bin fetch must not be classified as a download: {outcome:?}"
    );

    daemon.shutdown().await;
    server.abort();
}
