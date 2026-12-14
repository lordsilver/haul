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
use haul_cdp::{BrowserDaemon, CdpClient, CheckOutcome, DaemonConfig, probe};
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
