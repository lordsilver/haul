//! Ordering, scheduling and cleanup faults against an in-process mock browser,
//! and crash recovery and context churn against a real one (`HAUL_CHROMIUM`).

use std::time::{Duration, Instant};

use futures_util::{SinkExt, StreamExt};
use haul_cdp::{BrowserDaemon, CancelSignal, CdpClient, CheckOutcome, DaemonConfig, probe};
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio_tungstenite::tungstenite::Message;

/// Serves one client. `answer` gets a command's method and session, and gives
/// the messages to send for it, in order: a `null` stands for the reply's
/// place, and an empty list leaves the command without an answer.
async fn mock(answer: impl Fn(&str, &str) -> Vec<Value> + Send + 'static) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let ws = tokio_tungstenite::accept_async(stream).await.unwrap();
        let (mut sink, mut stream) = ws.split();
        while let Some(Ok(Message::Text(text))) = stream.next().await {
            let req: Value = serde_json::from_str(&text).unwrap();
            let method = req["method"].as_str().unwrap();
            // Fed and then flushed once, so the client reads them back to back.
            for mut message in answer(method, req["sessionId"].as_str().unwrap_or_default()) {
                if message.get("method").is_none() {
                    message = json!({ "id": req["id"], "result": message });
                }
                let _ = sink.feed(Message::Text(message.to_string().into())).await;
            }
            let _ = sink.flush().await;
        }
    });
    format!("ws://{addr}")
}

fn page(id: &str, context: &str) -> Value {
    json!({ "targetId": id, "type": "page", "url": "https://one.example/", "browserContextId": context })
}

#[tokio::test]
async fn target_events_after_a_snapshot_are_not_undone_by_it() {
    let url = mock(|method, _| match method {
        "Target.getTargets" => vec![
            json!({ "targetInfos": [page("T1", "ctx-1"), page("OLD", "ctx-1")] }),
            json!({ "method": "Target.targetCreated", "params": { "targetInfo": page("T2", "ctx-2") } }),
            json!({ "method": "Target.targetDestroyed", "params": { "targetId": "OLD" } }),
        ],
        _ => vec![json!({})],
    })
    .await;
    let client = CdpClient::connect(&url).await.unwrap();
    client.sync_targets().await.unwrap();
    client.call("Test.barrier", json!({})).await.unwrap();

    // A pass whose page is missing here takes it for closed.
    let (pages, _) = client.context_pages_cached("ctx-2", "T2");
    assert_eq!(pages, ["T2"]);
    let (pages, _) = client.context_pages_cached("ctx-1", "T1");
    assert_eq!(pages, ["T1"], "a closed page came back");
}

#[tokio::test]
async fn a_reply_without_targets_leaves_the_registry_alone() {
    let url = mock(|_, _| vec![json!({})]).await;
    let client = CdpClient::connect(&url).await.unwrap();
    client.register_target(haul_cdp::TargetInfo {
        target_id: "T1".into(),
        target_type: "page".into(),
        url: "https://one.example/".into(),
        browser_context_id: Some("ctx-1".into()),
    });
    assert!(client.sync_targets().await.is_err());
    assert_eq!(client.context_pages_cached("ctx-1", "T1").0, ["T1"]);
}

/// Frames that keep loading while the check's cookie is already there.
async fn busy_frames() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let ws = tokio_tungstenite::accept_async(stream).await.unwrap();
        let (mut sink, mut stream) = ws.split();
        let mut tick = tokio::time::interval(Duration::from_millis(50));
        loop {
            tokio::select! {
                _ = tick.tick() => {
                    let event = json!({
                        "method": "Page.frameNavigated",
                        "sessionId": "S1",
                        "params": { "frame": { "id": "ad", "parentId": "T1", "url": "https://ads.example/" } }
                    });
                    if sink.send(Message::Text(event.to_string().into())).await.is_err() { break; }
                }
                message = stream.next() => {
                    let Some(Ok(Message::Text(text))) = message else { break };
                    let req: Value = serde_json::from_str(&text).unwrap();
                    let result = match req["method"].as_str().unwrap() {
                        "Target.attachToTarget" => json!({ "sessionId": "S1" }),
                        "Page.getFrameTree" => json!({ "frameTree": { "frame": { "id": "T1", "url": "https://one.example/" } } }),
                        "Network.getCookies" => json!({ "cookies": [{ "name": "cf_clearance", "value": "abc123" }] }),
                        "DOM.getDocument" => json!({ "root": { "nodeId": 1 } }),
                        "DOM.querySelector" => json!({ "nodeId": 0 }),
                        _ => json!({}),
                    };
                    let reply = json!({ "id": req["id"], "result": result });
                    let _ = sink.send(Message::Text(reply.to_string().into())).await;
                }
            }
        }
    });
    format!("ws://{addr}")
}

#[tokio::test]
async fn busy_frames_do_not_hold_up_the_clearance_check() {
    let client = CdpClient::connect(&busy_frames().await).await.unwrap();
    let mut session = client.attach_target("T1").await.unwrap();
    let outcome =
        probe::wait_check_clear(&mut session, "https://one.example/", Duration::from_secs(3)).await;
    assert!(
        matches!(outcome, CheckOutcome::Cleared { .. }),
        "{outcome:?}"
    );
}

#[tokio::test]
async fn a_silent_command_ends_at_the_sessions_deadline() {
    let url = mock(|method, _| match method {
        "Target.attachToTarget" => vec![json!({ "sessionId": "S1" })],
        _ => vec![],
    })
    .await;
    let client = CdpClient::connect(&url).await.unwrap();
    let mut session = client.attach_target("T1").await.unwrap();
    let started = Instant::now();
    session.set_deadline(Some(started + Duration::from_millis(200)));
    assert!(session.call("DOM.getDocument", json!({})).await.is_err());
    assert!(session.call("DOM.getDocument", json!({})).await.is_err());
    // One timeout, not two for a world that was never the trouble.
    session.set_deadline(Some(Instant::now() + Duration::from_millis(200)));
    assert!(session.evaluate_apart("1").await.is_err());
    assert!(started.elapsed() < Duration::from_secs(2));
    assert_eq!(client.resources().pending, 0);
}

/// Sessions that end in every way a pass does, with a popup, frames, a
/// download left running and a command nobody answers.
#[tokio::test]
async fn a_thousand_passes_leave_nothing_behind() {
    let next = std::sync::atomic::AtomicUsize::new(0);
    let url = mock(move |method, session| {
        let n = next.load(std::sync::atomic::Ordering::Relaxed);
        match method {
            "Target.attachToTarget" => {
                let n = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
                vec![json!({ "sessionId": format!("S{n}") })]
            }
            "Page.navigate" => vec![
                json!({}),
                json!({ "method": "Target.targetCreated", "params": { "targetInfo": page(&format!("POP{n}"), &format!("ctx-{n}")) } }),
                json!({ "method": "Page.frameAttached", "sessionId": session, "params": { "frameId": format!("ad-{n}") } }),
                json!({ "method": "Browser.downloadWillBegin", "params": { "frameId": format!("POP{n}"), "guid": format!("guid-{n}"), "url": "https://files.example/video.mkv" } }),
            ],
            "Target.disposeBrowserContext" => vec![
                json!({ "method": "Target.targetDestroyed", "params": { "targetId": format!("POP{n}") } }),
                json!({ "method": "Target.targetDestroyed", "params": { "targetId": format!("T{n}") } }),
                json!({}),
            ],
            "Test.silent" => vec![],
            _ => vec![json!({})],
        }
    })
    .await;
    let client = CdpClient::connect(&url).await.unwrap();
    for n in 1..=1000 {
        let (target, context) = (format!("T{n}"), format!("ctx-{n}"));
        let session = client
            .attach_target_in_context(&target, Some(&context))
            .await
            .unwrap();
        session.set_auto_dismiss_dialogs(true);
        session.set_fetch_guard(|_| true);
        session.call("Page.navigate", json!({})).await.unwrap();
        let _ = tokio::time::timeout(Duration::ZERO, session.call("Test.silent", json!({}))).await;
        client.call("Test.barrier", json!({})).await.unwrap();
        assert_eq!(client.resources().downloads, 1, "pass {n}");
        drop(session);
        client
            .call("Target.disposeBrowserContext", json!({}))
            .await
            .unwrap();
    }
    assert_eq!(client.resources(), haul_cdp::Resources::default());
}

fn chromium(dir: &std::path::Path) -> Option<BrowserDaemon> {
    let exe = std::env::var_os("HAUL_CHROMIUM")?;
    Some(BrowserDaemon::new(DaemonConfig::chromium(
        exe,
        dir.join("cookies"),
        dir.join("profile"),
    )))
}

#[tokio::test]
async fn a_cancelled_pass_leaves_the_launch_to_the_others() {
    let dir = tempfile::tempdir().unwrap();
    let Some(daemon) = chromium(dir.path()) else {
        return;
    };
    let cancel = CancelSignal::new();
    let opening = daemon.open_pass_cancellable("one.example", None, Some(&cancel));
    tokio::select! {
        opened = opening => assert!(opened.is_err(), "opened before it was cancelled"),
        () = async {
            tokio::time::sleep(Duration::from_millis(40)).await;
            cancel.cancel();
            std::future::pending().await
        } => {}
        () = tokio::time::sleep(Duration::from_millis(80)) => {}
    }
    // Nobody asks again, and the browser still comes up.
    tokio::time::timeout(Duration::from_secs(20), async {
        while !daemon.is_running() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the launch went with the cancelled pass");
    let pid = daemon.pid();
    let pass = daemon.open_pass("two.example", None).await.unwrap();
    assert_eq!(daemon.pid(), pid, "a second browser was launched");
    pass.dispose().await;
    daemon.shutdown().await;
}

#[tokio::test]
async fn a_browser_crash_ends_its_passes_and_the_next_one_opens() {
    let dir = tempfile::tempdir().unwrap();
    let Some(daemon) = chromium(dir.path()) else {
        return;
    };
    for round in 0..3 {
        let mut one = daemon.open_pass("one.example", None).await.unwrap();
        let mut two = daemon.open_pass("two.example", None).await.unwrap();
        let client = daemon.client().await.unwrap();
        let _ = client.call("Browser.crash", json!({})).await;
        for pass in [&mut one, &mut two] {
            let gone = tokio::time::timeout(Duration::from_secs(5), async {
                while pass.session_mut().recv_event().await.is_some() {}
            });
            assert!(
                gone.await.is_ok(),
                "round {round}: a pass outlived its browser"
            );
        }
        let _ = one.finish().await;
        drop(two);
        assert_eq!(daemon.active_passes(), 0);
        assert_eq!(client.resources(), haul_cdp::Resources::default());
    }
    let pass = daemon.open_pass("three.example", None).await.unwrap();
    pass.finish().await.unwrap();
    daemon.shutdown().await;
}

/// Some pages stop their countdown while they do not have the focus, and a
/// window gives it to one page at a time.
#[tokio::test]
async fn every_open_page_has_the_focus() {
    let dir = tempfile::tempdir().unwrap();
    let Some(daemon) = chromium(dir.path()) else {
        return;
    };
    let mut passes = Vec::new();
    for site in ["one.example", "two.example", "three.example"] {
        passes.push(daemon.open_pass(site, None).await.unwrap());
    }
    for pass in &mut passes {
        let has = pass
            .session_mut()
            .evaluate_apart("document.hasFocus() && !document.hidden")
            .await
            .unwrap();
        assert_eq!(has, json!(true));
    }
    for pass in passes {
        pass.finish().await.unwrap();
    }
    daemon.shutdown().await;
}

/// `HAUL_SOAK` sets the number of contexts (30 by default).
#[tokio::test]
async fn opening_and_closing_contexts_returns_to_the_baseline() {
    let dir = tempfile::tempdir().unwrap();
    let Some(daemon) = chromium(dir.path()) else {
        return;
    };
    let rounds = std::env::var("HAUL_SOAK")
        .ok()
        .and_then(|n| n.parse().ok())
        .unwrap_or(30usize);
    let client = daemon.client().await.unwrap();
    for n in (0..rounds).step_by(3) {
        let site = format!("site{n}.example");
        let cancel = CancelSignal::new();
        let (finished, dropped, cancelled) = tokio::join!(
            daemon.open_pass(&site, None),
            daemon.open_pass(&site, None),
            async {
                tokio::select! {
                    opened = daemon.open_pass_cancellable(&site, None, Some(&cancel)) => drop(opened),
                    () = async {
                        tokio::time::sleep(Duration::from_millis(n as u64 % 40)).await;
                        cancel.cancel();
                        std::future::pending().await
                    } => {}
                }
            }
        );
        finished.unwrap().finish().await.unwrap();
        drop(dropped.unwrap());
        let () = cancelled;
    }
    // Contexts closed without waiting for the browser's word go in a moment.
    // The browser's own pages and extensions all live in its default one.
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        client.sync_targets().await.unwrap();
        let contexts = client
            .call("Target.getBrowserContexts", json!({}))
            .await
            .unwrap();
        let left = contexts["browserContextIds"].as_array().unwrap().len();
        let targets = client.call("Target.getTargets", json!({})).await.unwrap();
        let pages = targets["targetInfos"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|t| t["type"] == "page")
            .count();
        let held = haul_cdp::Resources {
            targets: 0,
            target_contexts: 0,
            ..client.resources()
        };
        if left == 0
            && pages == 1
            && held == haul_cdp::Resources::default()
            && daemon.active_passes() == 0
        {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "{left} contexts and {pages} pages left, {held:?}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    daemon.shutdown().await;
}
