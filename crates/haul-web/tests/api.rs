//! The HTTP API in front of a real engine, as a browser and as scripts see it.

use std::time::Duration;

use haul_core::{Config, Engine, Options};
use reqwest::{
    StatusCode,
    header::{CONTENT_SECURITY_POLICY, CONTENT_TYPE, HOST, ORIGIN},
};
use serde_json::{Value, json};

struct Server {
    _tmp: tempfile::TempDir,
    base: String,
    port: u16,
    http: reqwest::Client,
}

async fn start() -> Server {
    start_with(Config::default()).await
}

async fn start_with(config: Config) -> Server {
    let tmp = tempfile::tempdir().unwrap();
    let engine = Engine::start(Options {
        data_dir: tmp.path().join("data"),
        download_dir: Some(tmp.path().join("dl")),
        config: Some(config),
        recycle_bin: Some(tmp.path().join("bin")),
    })
    .await
    .unwrap();
    // Nothing should leave the machine during these tests.
    engine.set_paused(true);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(haul_web::serve(listener, engine, None));
    Server {
        _tmp: tmp,
        base: format!("http://127.0.0.1:{port}"),
        port,
        http: reqwest::Client::new(),
    }
}

impl Server {
    async fn post(&self, path: &str, body: Value) -> reqwest::Response {
        self.http
            .post(format!("{}{path}", self.base))
            .json(&body)
            .send()
            .await
            .unwrap()
    }

    async fn state(&self) -> Value {
        self.http
            .get(format!("{}/api/state", self.base))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap()
    }
}

#[tokio::test]
async fn serves_the_ui_with_a_strict_policy() {
    let s = start().await;
    let page = s.http.get(format!("{}/", s.base)).send().await.unwrap();
    assert_eq!(page.status(), StatusCode::OK);
    let csp = page
        .headers()
        .get(CONTENT_SECURITY_POLICY)
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    assert!(csp.contains("frame-ancestors 'none'"), "{csp}");
    assert!(page.text().await.unwrap().contains("<title>Haul</title>"));
    for asset in [
        "/assets/app.js",
        "/assets/index.css",
        "/theme.js",
        "/icon.svg",
        "/favicon.ico",
    ] {
        let r = s
            .http
            .get(format!("{}{asset}", s.base))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK, "{asset}");
        let etag = r
            .headers()
            .get("etag")
            .unwrap()
            .to_str()
            .unwrap()
            .to_string();
        let cached = s
            .http
            .get(format!("{}{asset}", s.base))
            .header("if-none-match", &etag)
            .send()
            .await
            .unwrap();
        assert_eq!(cached.status(), StatusCode::NOT_MODIFIED, "{asset}");
    }
    let raw_http = reqwest::Client::builder().no_gzip().build().unwrap();
    let gz = raw_http
        .get(format!("{}/assets/app.js", s.base))
        .header("accept-encoding", "gzip")
        .send()
        .await
        .unwrap();
    assert_eq!(gz.status(), StatusCode::OK);
    assert_eq!(
        gz.headers()
            .get("content-encoding")
            .and_then(|v| v.to_str().ok()),
        Some("gzip")
    );
    let gz_bytes = gz.bytes().await.unwrap();
    assert!(gz_bytes.starts_with(&[0x1f, 0x8b]), "valid gzip header");
}

#[tokio::test]
async fn refuses_foreign_hosts_and_origins() {
    let s = start().await;
    // DNS rebinding: the right address under someone else's name.
    let r = s
        .http
        .get(format!("{}/api/state", s.base))
        .header(HOST, "evil.example")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::FORBIDDEN);

    let add = |origin: Option<&'static str>| {
        let mut req = s
            .http
            .post(format!("{}/api/add", s.base))
            .json(&json!({"text": "https://a.example/x.zip"}));
        if let Some(o) = origin {
            req = req.header(ORIGIN, o);
        }
        req.send()
    };
    assert_eq!(
        add(Some("https://evil.example")).await.unwrap().status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        add(Some("null")).await.unwrap().status(),
        StatusCode::FORBIDDEN
    );
    let own = format!("http://localhost:{}", s.port).leak();
    assert_eq!(add(Some(own)).await.unwrap().status(), StatusCode::OK);
    assert_eq!(
        add(None).await.unwrap().status(),
        StatusCode::OK,
        "scripts send no Origin"
    );
    // Cross-site browser navigation or subresource request to /api/* is refused.
    let cross_site = s
        .http
        .get(format!("{}/api/diagnostics", s.base))
        .header("sec-fetch-site", "cross-site")
        .send()
        .await
        .unwrap();
    assert_eq!(cross_site.status(), StatusCode::FORBIDDEN);
    assert_eq!(s.state().await["items"].as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn adds_imports_and_controls_items() {
    let s = start().await;
    let r: Value = s
        .post("/api/add", json!({"text": "x https://a.example/f/one.rar y https://b.example/g/one.rar ftp://z", "package": "Pkg"}))
        .await
        .json()
        .await
        .unwrap();
    assert_eq!(
        r,
        json!({"added": 1, "merged": 1, "duplicates": 0, "invalid": 0, "wrappers": 0, "pages": 0, "reread": 0})
    );

    let links_file = || {
        reqwest::multipart::Form::new().part(
            "file",
            reqwest::multipart::Part::bytes(
                b"https://c.example/two.zip\nhttps://a.example/f/one.rar".to_vec(),
            )
            .file_name("links.txt"),
        )
    };
    // Read for the Add dialog: the links come back and nothing is added.
    let before = s.state().await["items"].as_array().unwrap().len();
    let r: Value = s
        .http
        .post(format!("{}/api/container/read", s.base))
        .multipart(links_file())
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        r,
        json!({"links": ["https://c.example/two.zip", "https://a.example/f/one.rar"], "package": ""})
    );
    assert_eq!(s.state().await["items"].as_array().unwrap().len(), before);

    let form = links_file();
    let r: Value = s
        .http
        .post(format!("{}/api/container", s.base))
        .multipart(form)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        (r["added"].as_u64(), r["duplicates"].as_u64()),
        (Some(1), Some(1))
    );

    let state = s.state().await;
    assert_eq!(
        (state["desktop"].as_bool(), state["paused"].as_bool()),
        (Some(false), Some(true))
    );
    let items = state["items"].as_array().unwrap();
    assert_eq!(items[0]["mirrors"], json!(["a.example", "b.example"]));
    assert_eq!(items[0]["package"], "Pkg");
    assert_eq!(items[0]["verifying"], "", "not comparing anything");
    let id = items[0]["id"].as_str().unwrap();

    assert_eq!(
        s.post(&format!("/api/item/{id}/browse"), json!({}))
            .await
            .status(),
        StatusCode::NOT_IMPLEMENTED
    );
    assert_eq!(
        s.post(&format!("/api/item/{id}/explode"), json!({}))
            .await
            .status(),
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        s.post("/api/item/nope/pause", json!({})).await.status(),
        StatusCode::NOT_FOUND
    );
    let bad = s
        .post(
            &format!("/api/item/{id}/direct"),
            json!({"url": "file:///etc/passwd"}),
        )
        .await;
    assert_eq!(bad.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        s.post(&format!("/api/item/{id}/pause"), json!({}))
            .await
            .status(),
        StatusCode::OK
    );
    assert_eq!(s.state().await["items"][0]["status"], "paused");

    s.post(
        "/api/settings",
        json!({"max_total": 3, "rate_limit_mbps": 2.5}),
    )
    .await;
    let state = s.state().await;
    assert_eq!(
        (state["max_total"].as_u64(), state["rate"].as_f64()),
        (Some(3), Some(2.5e6))
    );

    assert_eq!(
        s.post("/api/host/a.example/route/sideways", json!({}))
            .await
            .status(),
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        s.post(&format!("/api/item/{id}/remove"), json!({}))
            .await
            .status(),
        StatusCode::OK
    );
    assert_eq!(s.state().await["items"].as_array().unwrap().len(), 1);
}

/// Reads the event stream until `want` shows up in it.
async fn read_until(events: &mut reqwest::Response, seen: &mut String, want: &str) {
    let found = tokio::time::timeout(Duration::from_secs(5), async {
        while !seen.contains(want) {
            let chunk = events.chunk().await.unwrap().unwrap();
            seen.push_str(&String::from_utf8_lossy(&chunk));
        }
    })
    .await;
    assert!(found.is_ok(), "no {want:?} in {seen}");
}

#[tokio::test]
async fn streams_state_events() {
    let s = start().await;
    let mut events = s
        .http
        .get(format!("{}/api/events", s.base))
        .send()
        .await
        .unwrap();
    assert_eq!(events.headers()["content-type"], "text/event-stream");
    let mut seen = String::new();
    read_until(&mut events, &mut seen, "event: state").await;
    assert!(
        seen.contains(r#""rev":"#),
        "state event must carry rev: {seen}"
    );
    let rev_before = s.state().await["rev"].as_u64().unwrap();
    s.post("/api/add", json!({"text": "https://a.example/pushed.zip"}))
        .await;
    read_until(&mut events, &mut seen, "pushed.zip").await;
    let rev_after = s.state().await["rev"].as_u64().unwrap();
    assert!(
        rev_after > rev_before,
        "rev must increase monotonically on structural mutations ({rev_before} -> {rev_after})"
    );
}

/// What the engine has to tell (a download that failed) comes as a
/// `notice` event, for the page to show while it has the person's
/// attention.
#[tokio::test]
async fn streams_what_the_engine_has_to_tell() {
    let app = axum::Router::new().route(
        "/gone.bin",
        axum::routing::get(|| async { StatusCode::NOT_FOUND }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let host = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let s = start().await;
    let mut events = s
        .http
        .get(format!("{}/api/events", s.base))
        .send()
        .await
        .unwrap();
    let mut seen = String::new();
    read_until(&mut events, &mut seen, "event: state").await;
    s.post("/api/add", json!({ "text": format!("{host}/gone.bin") }))
        .await;
    s.post("/api/global/resume", json!({})).await;
    read_until(&mut events, &mut seen, "event: notice").await;
    read_until(&mut events, &mut seen, "Download failed").await;
    assert!(seen.contains(r#""kind":"failed""#), "{seen}");
}

#[tokio::test]
async fn settings_round_trip_and_secrets_stay_out_of_the_stream() {
    let s = start().await;
    assert_eq!(s.state().await["theme"], "system");
    let ok = s
        .post(
            "/api/settings",
            json!({"theme": "dark", "1fichier_key": "s3cret", "watch_clipboard": true, "recycle_on_remove": true}),
        )
        .await;
    assert_eq!(ok.status(), StatusCode::OK);
    let state = s.state().await;
    assert_eq!(
        (
            state["theme"].as_str(),
            state["watch_clipboard"].as_bool(),
            state["recycle_on_remove"].as_bool()
        ),
        (Some("dark"), Some(true), Some(true))
    );
    assert!(
        !state.to_string().contains("s3cret"),
        "secrets never ride the state stream"
    );

    let settings: Value = s
        .http
        .get(format!("{}/api/settings", s.base))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(settings["accounts"]["1fichier_key"], "s3cret");
    assert_eq!(settings["theme"], "dark");

    for bad in [
        json!({"theme": "purple"}),
        json!({"max_total": "many"}),
        json!({"proxy": "ftp://nope"}),
        json!({"download_dir": "relative/path"}),
        json!({"user_agent": "Example/1.0"}),
        json!({"no_such_setting": 1}),
    ] {
        let r = s.post("/api/settings", bad.clone()).await;
        assert_eq!(r.status(), StatusCode::BAD_REQUEST, "{bad}");
    }
    let folder = s
        .post("/api/host/example.com/folder", json!({"folder": "Example"}))
        .await;
    assert_eq!(folder.status(), StatusCode::OK);
    let preferred = s
        .post(
            "/api/host/example.com/preferred",
            json!({"preferred": true}),
        )
        .await;
    assert_eq!(preferred.status(), StatusCode::OK);
    let missing = s.post("/api/host/example.com/folder", json!({})).await;
    assert!(missing.status().is_client_error(), "{}", missing.status());
    let gone = s.post("/api/item/no-such-id/remove", json!({})).await;
    assert_eq!(gone.status(), StatusCode::NOT_FOUND);

    let picker = s.post("/api/settings/download-dir/pick", json!({})).await;
    assert_eq!(picker.status(), StatusCode::NOT_IMPLEMENTED);
}

#[tokio::test]
async fn reorders_the_preferred_hosts() {
    let s = start().await;
    // The preferred hosts in their order, as the state lists them.
    let preferred = |state: Value| -> Vec<String> {
        state["hosts"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|h| !h["preferred"].is_null())
            .map(|h| h["name"].as_str().unwrap().to_string())
            .collect()
    };
    let star = s
        .post(
            "/api/host/1fichier.com/preferred",
            json!({"preferred": true}),
        )
        .await;
    assert_eq!(star.status(), StatusCode::OK);
    assert_eq!(
        preferred(s.state().await),
        [
            "pixeldrain.com",
            "vikingfile.com",
            "mega.nz",
            "megaup.net",
            "1fichier.com"
        ]
    );

    let r = s
        .post(
            "/api/preferred-hosts",
            json!({"hosts": ["1fichier.com", "pixeldrain.com"]}),
        )
        .await;
    assert_eq!(r.status(), StatusCode::OK);
    assert_eq!(
        preferred(s.state().await),
        ["1fichier.com", "pixeldrain.com"]
    );

    for bad in [
        json!({"hosts": ["a.example", "A.example"]}),
        json!({"hosts": ["a.example", " "]}),
    ] {
        let r = s.post("/api/preferred-hosts", bad.clone()).await;
        assert_eq!(r.status(), StatusCode::BAD_REQUEST, "{bad}");
        let body: Value = r.json().await.unwrap();
        assert!(body["error"].as_str().is_some_and(|e| !e.is_empty()));
    }
    for bad in [
        json!({}),
        json!({"hosts": [1]}),
        json!({"hosts": "a.example"}),
    ] {
        let r = s.post("/api/preferred-hosts", bad.clone()).await;
        assert!(r.status().is_client_error(), "{bad}: {}", r.status());
    }
    assert_eq!(
        preferred(s.state().await),
        ["1fichier.com", "pixeldrain.com"],
        "refused lists change nothing"
    );
}

/// Asking for an update when GitHub can't be reached says so.
#[tokio::test]
async fn checking_for_an_update_reports_a_failure() {
    let mut config = Config::default();
    // Nothing listens there.
    config.endpoints.github_api = "http://127.0.0.1:9".into();
    let s = start_with(config).await;
    let r = s
        .http
        .post(format!("{}/api/update/check", s.base))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 502);
}

/// `/api/container` answers as `/api/add` does, over every file uploaded.
#[tokio::test]
async fn importing_counts_wrapper_links() {
    let mut config = Config::default();
    // Nothing listens there: the wrappers stay on this machine.
    config.endpoints.filecrypt = "http://127.0.0.1:9".into();
    let s = start_with(config).await;
    let file = |name: &str, links: &str| {
        reqwest::multipart::Part::bytes(links.as_bytes().to_vec()).file_name(name.to_string())
    };
    let form = reqwest::multipart::Form::new()
        .part(
            "file",
            file("one.txt", "https://filecrypt.cc/Container/abc.html"),
        )
        .part(
            "file",
            file("two.txt", "https://filecrypt.cc/Container/def.html"),
        );
    let r: Value = s
        .http
        .post(format!("{}/api/container", s.base))
        .multipart(form)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        r,
        json!({"added": 0, "merged": 0, "duplicates": 0, "invalid": 0, "wrappers": 2, "pages": 0, "reread": 0})
    );
}

#[tokio::test]
async fn wrappers_have_their_own_list_and_actions() {
    // A container that asks for its password waits for a person.
    let app = axum::Router::new().route(
        "/Container/abc.html",
        axum::routing::get(|| async { r#"<input type="password" name="password">"# }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let filecrypt = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let mut config = Config::default();
    config.endpoints.filecrypt = filecrypt;
    let s = start_with(config).await;
    let page = "https://filecrypt.cc/Container/abc.html";
    let r: Value = s
        .post("/api/add", json!({ "text": page }))
        .await
        .json()
        .await
        .unwrap();
    assert_eq!(
        (r["added"].as_u64(), r["wrappers"].as_u64()),
        (Some(0), Some(1))
    );
    let mut state = s.state().await;
    for _ in 0..100 {
        if state["wrappers"][0]["status"] == "captcha" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
        state = s.state().await;
    }
    let w = &state["wrappers"][0];
    assert_eq!(
        (w["status"].as_str(), w["url"].as_str(), w["host"].as_str()),
        (Some("captcha"), Some(page), Some("filecrypt.cc"))
    );
    assert_eq!(w["open_urls"], json!([page]));
    assert_eq!(state["items"], json!([]), "a wrapper is no download");
    let id = w["id"].as_str().unwrap().to_string();

    let r: Value = s
        .post(&format!("/api/wrapper/{id}/start"), json!({}))
        .await
        .json()
        .await
        .unwrap();
    assert_eq!(r, json!({"started": 0}));
    assert_eq!(
        s.post(&format!("/api/wrapper/{id}/explode"), json!({}))
            .await
            .status(),
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        s.post(&format!("/api/wrapper/{id}/remove"), json!({}))
            .await
            .status(),
        StatusCode::OK
    );
    assert_eq!(s.state().await["wrappers"], json!([]));
    assert_eq!(
        s.post(&format!("/api/wrapper/{id}/remove"), json!({}))
            .await
            .status(),
        StatusCode::NOT_FOUND
    );
}

/// One request acts on many items and says what became of each; an id that
/// is not there is named, the rest are done.
#[tokio::test]
async fn acts_on_many_items_in_one_request() {
    let s = start().await;
    s.post(
        "/api/add",
        json!({ "text": "https://site.example/a.bin https://site.example/b.bin https://site.example/c.bin" }),
    )
    .await;
    let ids: Vec<String> = s.state().await["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["id"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(ids.len(), 3);
    let mut asked = ids.clone();
    asked.push("abc123".into());
    let r: Value = s
        .post("/api/items/pause", json!({ "ids": asked }))
        .await
        .json()
        .await
        .unwrap();
    assert_eq!(r["done"], 3);
    assert_eq!(
        r["failed"],
        json!([{"id": "abc123", "error": "no such item"}])
    );
    let state = s.state().await;
    for i in state["items"].as_array().unwrap() {
        assert_eq!(i["status"], "paused");
    }
    let r: Value = s
        .post("/api/items/remove", json!({ "ids": ids }))
        .await
        .json()
        .await
        .unwrap();
    assert_eq!(r["done"], 3);
    assert_eq!(s.state().await["items"], json!([]));
    assert_eq!(
        s.post("/api/items/explode", json!({ "ids": [] }))
            .await
            .status(),
        StatusCode::BAD_REQUEST
    );
    let r: Value = s
        .post("/api/wrappers/start", json!({ "ids": ["abc123"] }))
        .await
        .json()
        .await
        .unwrap();
    assert_eq!(r["failed"][0]["error"], "no such wrapper");
}

/// A setting that cannot be is the asker's error, a 400, wherever it is set.
#[tokio::test]
async fn a_setting_that_cannot_be_is_a_bad_request() {
    let s = start().await;
    for (path, body) in [
        ("/api/settings", json!({"no_such_setting": 1})),
        ("/api/host/ /disabled", json!({"disabled": true})),
        (
            "/api/preferred-hosts",
            json!({"hosts": ["a.example", "A.example"]}),
        ),
    ] {
        assert_eq!(
            s.post(path, body).await.status(),
            StatusCode::BAD_REQUEST,
            "{path}"
        );
    }
}

/// A settings file that cannot be written is this computer's trouble, a
/// 500, whichever setting it was.
#[cfg(unix)]
#[tokio::test]
async fn a_settings_file_that_cannot_be_written_is_a_server_error() {
    use std::os::unix::fs::PermissionsExt;
    let tmp = tempfile::tempdir().unwrap();
    let data = tmp.path().join("data");
    let engine = Engine::start(Options {
        data_dir: data.clone(),
        download_dir: Some(tmp.path().join("dl")),
        config: None,
        recycle_bin: None,
    })
    .await
    .unwrap();
    engine.set_paused(true);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(haul_web::serve(listener, engine, None));
    // No new file can be made in the data folder, so no new settings file.
    std::fs::set_permissions(&data, std::fs::Permissions::from_mode(0o555)).unwrap();
    let http = reqwest::Client::new();
    let status = http
        .post(format!("{base}/api/host/a.example/disabled"))
        .json(&json!({"disabled": true}))
        .send()
        .await
        .unwrap()
        .status();
    std::fs::set_permissions(&data, std::fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
}

#[tokio::test]
async fn diagnostics_tell_what_happened_without_secrets() {
    let s = start().await;
    s.post(
        "/api/settings",
        json!({"1fichier_key": "s3cret-key", "proxy": "socks5://me:s3cret-pw@proxy.example:1080"}),
    )
    .await;
    s.post(
        "/api/add",
        json!({"text": "https://mega.nz/file/abc#s3cret-mega-key https://a.example/x.zip"}),
    )
    .await;
    let r = s
        .http
        .get(format!("{}/api/diagnostics", s.base))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    let disposition = r.headers()["content-disposition"]
        .to_str()
        .unwrap()
        .to_string();
    assert!(
        disposition.starts_with("attachment; filename=\"haul-report-")
            && disposition.ends_with(".zip\""),
        "{disposition}"
    );
    let bytes = r.bytes().await.unwrap();
    let mut zip = zip::ZipArchive::new(std::io::Cursor::new(bytes.to_vec())).unwrap();
    let names: Vec<String> = zip.file_names().map(|n| n.unwrap().to_string()).collect();
    assert!(names.contains(&"report.json".to_string()), "{names:?}");
    assert!(names.contains(&"timeline.txt".to_string()), "{names:?}");
    let mut timeline = String::new();
    std::io::Read::read_to_string(&mut zip.by_name("timeline.txt").unwrap(), &mut timeline)
        .unwrap();
    assert!(!timeline.contains("s3cret"), "{timeline}");
    let mut text = String::new();
    std::io::Read::read_to_string(&mut zip.by_name("report.json").unwrap(), &mut text).unwrap();
    assert!(!text.contains("s3cret"), "{text}");
    let report: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(report["about"]["haul"], env!("CARGO_PKG_VERSION"));
    assert_eq!(report["about"]["desktop"], false);
    // Each row once, with what the UI shows of it beside the engine's
    // fields, and each host once, with its measures.
    let rows = report["rows"].as_array().unwrap();
    assert_eq!(rows.len(), 2, "{rows:?}");
    assert!(
        rows.iter().all(|r| r["view"]["list"].is_string()),
        "{rows:?}"
    );
    assert!(
        rows.iter().all(|r| r["view"].get("mirrors").is_some()),
        "host names, not links"
    );
    assert!(
        rows.iter().all(|r| r["view"].get("done").is_none()),
        "said once"
    );
    let hosts = report["hosts"].as_array().unwrap();
    let names: Vec<&str> = hosts.iter().filter_map(|h| h["name"].as_str()).collect();
    let mut unique = names.clone();
    unique.dedup();
    assert_eq!(names.len(), unique.len(), "{names:?}");
    assert!(report.get("view").is_none());
    assert_eq!(report["settings"]["accounts"]["1fichier_key"], true);
    assert_eq!(report["settings"]["accounts"]["pixeldrain_key"], false);
    assert_eq!(
        report["settings"]["proxy"],
        "socks5://proxy.example:1080 (with credentials)"
    );
    let links: Vec<&str> = report["rows"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["mirrors"][0].as_str().unwrap())
        .collect();
    assert_eq!(
        links,
        ["https://mega.nz/file/abc", "https://a.example/x.zip"]
    );

    let save = s.post("/api/diagnostics/save", json!({})).await;
    assert_eq!(save.status(), StatusCode::NOT_IMPLEMENTED);
}

#[tokio::test]
async fn every_error_is_json() {
    let s = start().await;
    let url = |path: &str| format!("{}{path}", s.base);
    let answers = [
        s.http
            .post(url("/api/add"))
            .header(CONTENT_TYPE, "application/json")
            .body("{")
            .send()
            .await
            .unwrap(),
        s.post("/api/add", json!({"txt": "no text field"})).await,
        s.http.get(url("/api/no-such-route")).send().await.unwrap(),
        s.http.get(url("/api/add")).send().await.unwrap(),
        s.http
            .get(url("/api/state"))
            .header(HOST, "evil.example")
            .send()
            .await
            .unwrap(),
    ];
    for r in answers {
        let status = r.status();
        assert!(status.is_client_error(), "{status}");
        let body: Value = r.json().await.unwrap();
        assert!(
            body["error"].as_str().is_some_and(|e| !e.is_empty()),
            "{status}: {body}"
        );
    }
}

#[tokio::test]
async fn places_and_reveal_are_limited_to_the_app() {
    let s = start().await;
    // Only the app's own places open, and nothing a caller names.
    assert_eq!(
        s.post("/api/open/etc", json!({})).await.status(),
        StatusCode::BAD_REQUEST
    );
    s.post("/api/add", json!({"text": "https://a.example/f.zip"}))
        .await;
    let id = s.state().await["items"][0]["id"]
        .as_str()
        .unwrap()
        .to_string();
    let reveal = s.post(&format!("/api/item/{id}/reveal"), json!({})).await;
    assert_eq!(reveal.status(), StatusCode::NOT_FOUND, "nothing saved yet");
}
