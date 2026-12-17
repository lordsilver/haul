//! Resolvers against local stand-ins for each host's API. These pin the
//! request shapes the resolvers send and how they read the answers; whether
//! the real hosts still answer that way is a separate, live question.

use std::{
    collections::HashMap,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};

use axum::{
    Form, Json, Router,
    extract::{Path, Query},
    http::{HeaderMap, StatusCode},
    response::IntoResponse,
    routing::{get, post},
};
use serde_json::{Value, json};

use super::*;
use crate::config::Endpoints;

async fn serve(app: Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{addr}")
}

fn config(base: &str) -> Config {
    Config {
        endpoints: Endpoints {
            pixeldrain: base.into(),
            gofile: base.into(),
            buzzheavier: base.into(),
            onefichier: base.into(),
            onefichier_site: base.into(),
            rapidgator: base.into(),
            nitroflare: base.into(),
            dlc_service: format!("{base}/dlc"),
            fileguard: base.into(),
            filecrypt: base.into(),
            vikingfile: base.into(),
            mega: base.into(),
            rootz: base.into(),
            mediafire: base.into(),
            github_api: base.into(),
            mirrored: base.into(),
            router: format!("{base}/igddesc.xml"),
            ip_echo: format!("{base}/ip"),
            nordvpn: base.into(),
        },
        ..Config::default()
    }
}

fn http() -> Http {
    Http::new(None, "test-agent").unwrap()
}

/// A context with everything going over one `Http`, the key service too.
fn context<'a>(http: &'a Http, cfg: &'a Config, tokens: &'a Tokens) -> Cx<'a> {
    Cx {
        http,
        cfg,
        tokens,
        key_service: http,
    }
}

#[tokio::test]
async fn pixeldrain_file_list_and_captcha() {
    let app = Router::new()
        .route(
            "/api/file/{id}/info",
            get(|Path(id): Path<String>, headers: HeaderMap| async move {
                let auth = headers.get("authorization").map(|v| v.to_str().unwrap().to_string());
                match id.as_str() {
                    "abc" => Json(json!({"name": "a.zip", "size": 1234, "auth": auth, "hash_sha256": "AB".repeat(32)}))
                        .into_response(),
                    "busy" => Json(json!({"name": "b.zip", "size": 1, "availability": "file_rate_limited_captcha_required"}))
                        .into_response(),
                    _ => StatusCode::NOT_FOUND.into_response(),
                }
            }),
        )
        .route(
            "/api/list/{id}",
            get(|| async {
                Json(json!({"files": [{"id": "f1", "name": "one.rar", "size": 10}, {"id": "f2", "name": "two.rar", "size": 20}]}))
            }),
        );
    let base = serve(app).await;
    let mut cfg = config(&base);
    cfg.accounts
        .insert("pixeldrain_key".into(), "secret".into());
    let (http, tokens) = (http(), Tokens::default());
    let cx = context(&http, &cfg, &tokens);

    let file = pixeldrain::resolve(&cx, "https://pixeldrain.com/u/abc")
        .await
        .unwrap();
    assert_eq!(file.len(), 1);
    assert_eq!(file[0].url, format!("{base}/api/file/abc?download"));
    assert_eq!(
        (file[0].name.as_deref(), file[0].size),
        (Some("a.zip"), Some(1234))
    );
    let sha = Checksum::from_hex(Algo::Sha256, &"ab".repeat(32));
    assert_eq!(file[0].checksum, sha);
    // Basic auth with an empty user and the key as password.
    assert_eq!(
        file[0].headers.get("Authorization").map(String::as_str),
        Some("Basic OnNlY3JldA==")
    );

    let list = pixeldrain::resolve(&cx, "https://pixeldrain.com/l/xyz")
        .await
        .unwrap();
    let names: Vec<_> = list
        .iter()
        .map(|e| (e.name.clone().unwrap(), e.url.clone()))
        .collect();
    assert_eq!(
        names,
        [
            ("one.rar".into(), format!("{base}/api/file/f1?download")),
            ("two.rar".into(), format!("{base}/api/file/f2?download"))
        ]
    );

    assert!(matches!(
        pixeldrain::resolve(&cx, "https://pixeldrain.com/u/busy").await,
        Err(ResolveError::NeedsUser(_, m)) if m.contains("captcha")
    ));
    assert_eq!(
        pixeldrain::resolve(&cx, "https://pixeldrain.com/u/gone").await,
        Err(ResolveError::gone("pixeldrain: HTTP 404"))
    );
    assert_eq!(
        pixeldrain::look(&cx, "https://pixeldrain.com/u/abc").await,
        Look::Found(Probed {
            name: "a.zip".into(),
            size: Some(1234),
            checksum: sha,
        })
    );
    assert_eq!(
        pixeldrain::look(&cx, "https://pixeldrain.com/l/xyz").await,
        Look::Unknown
    );
    // A deleted file is gone before anyone starts it, as when it is
    // downloaded.
    assert_eq!(
        pixeldrain::look(&cx, "https://pixeldrain.com/u/gone").await,
        Look::Gone("pixeldrain: the file was deleted".into())
    );
}

#[tokio::test]
async fn pixeldrain_filesystem_file_and_dir() {
    let app = Router::new().route(
        "/api/filesystem/{*path}",
        get(|Path(path): Path<String>| async move {
            match path.as_str() {
                "abc12345" => Json(json!({
                    "path": [{
                        "type": "file",
                        "name": "archive.part1.rar",
                        "file_size": 4096,
                        "sha256_sum": "a".repeat(64),
                        "id": "abc12345",
                    }],
                    "base_index": 0,
                    "children": [],
                }))
                .into_response(),
                "dir12345" => Json(json!({
                    "path": [{
                        "type": "dir",
                        "name": "Example.Set",
                        "id": "dir12345",
                    }],
                    "base_index": 0,
                    "children": [
                        {
                            "type": "file",
                            "name": "archive.part1.rar",
                            "file_size": 2048,
                            "id": "child001",
                        },
                        {
                            "type": "file",
                            "name": "archive part2.rar",
                            "file_size": 1024,
                        },
                        {
                            "type": "dir",
                            "name": "nested",
                        },
                    ],
                }))
                .into_response(),
                _ => StatusCode::NOT_FOUND.into_response(),
            }
        }),
    );
    let base = serve(app).await;
    let cfg = config(&base);
    let (http, tokens) = (http(), Tokens::default());
    let cx = context(&http, &cfg, &tokens);

    let sha = Checksum::from_hex(Algo::Sha256, &"a".repeat(64));
    let file = pixeldrain::resolve(&cx, "https://pixeldrain.com/d/abc12345")
        .await
        .unwrap();
    assert_eq!(file.len(), 1);
    assert_eq!(
        file[0].url,
        format!("{base}/api/filesystem/abc12345?attach")
    );
    assert_eq!(file[0].name.as_deref(), Some("archive.part1.rar"));
    assert_eq!(file[0].size, Some(4096));
    assert_eq!(file[0].checksum, sha);

    assert_eq!(
        pixeldrain::look(&cx, "https://pixeldrain.com/d/abc12345").await,
        Look::Found(Probed {
            name: "archive.part1.rar".into(),
            size: Some(4096),
            checksum: sha,
        })
    );

    let dir = pixeldrain::resolve(&cx, "https://pixeldrain.com/d/dir12345")
        .await
        .unwrap();
    assert_eq!(dir.len(), 2);
    assert_eq!(dir[0].url, format!("{base}/api/filesystem/child001?attach"));
    assert_eq!(dir[0].name.as_deref(), Some("archive.part1.rar"));
    assert_eq!(
        dir[1].url,
        format!("{base}/api/filesystem/dir12345/archive%20part2.rar?attach")
    );
    assert_eq!(dir[1].size, Some(1024));

    assert_eq!(
        pixeldrain::look(&cx, "https://pixeldrain.com/d/gone1234").await,
        Look::Gone("pixeldrain: the file was deleted".into())
    );
}

#[tokio::test]
async fn gofile_asks_nothing_without_an_account_and_lists_folders_with_one() {
    let calls = Arc::new(AtomicUsize::new(0));
    let counter = calls.clone();
    let app = Router::new().route(
        "/contents/{id}",
        get(move |Path(id): Path<String>, Query(q): Query<HashMap<String, String>>, headers: HeaderMap| {
            counter.fetch_add(1, Ordering::SeqCst);
            async move {
                assert!(!q.contains_key("wt"), "no website token");
                assert_eq!(headers.get("authorization").unwrap(), "Bearer premium");
                if id == "locked" {
                    return Json(json!({"status": "error-passwordRequired"}));
                }
                Json(json!({"status": "ok", "data": {"children": {
                    "1": {"type": "file", "name": "x.7z", "size": 5, "link": "https://store.example/x.7z", "md5": "0123456789abcdef0123456789abcdef"},
                    "2": {"type": "folder", "children": {
                        "3": {"type": "file", "name": "y.7z", "size": 6, "link": "https://store.example/y.7z"}
                    }}
                }}}))
            }
        }),
    );
    let base = serve(app).await;
    let mut cfg = config(&base);
    let (http, tokens) = (http(), Tokens::default());

    let cx = context(&http, &cfg, &tokens);
    assert!(matches!(
        gofile::resolve(&cx, "https://gofile.io/d/abc").await,
        Err(ResolveError::NeedsUser(..))
    ));
    assert_eq!(calls.load(Ordering::SeqCst), 0, "gofile was not asked");

    cfg.accounts.insert("gofile_token".into(), "premium".into());
    let cx = context(&http, &cfg, &tokens);
    let entries = gofile::resolve(&cx, "https://gofile.io/d/abc")
        .await
        .unwrap();
    let names: Vec<_> = entries.iter().map(|e| e.name.clone().unwrap()).collect();
    assert_eq!(names, ["x.7z", "y.7z"]);
    assert_eq!(
        entries[0].checksum,
        Checksum::from_hex(Algo::Md5, "0123456789abcdef0123456789abcdef")
    );
    assert_eq!(entries[1].checksum, None);
    assert_eq!(
        entries[0].headers.get("Cookie").map(String::as_str),
        Some("accountToken=premium")
    );
    assert!(matches!(
        gofile::resolve(&cx, "https://gofile.io/d/locked").await,
        Err(ResolveError::NeedsUser(..))
    ));
}

#[tokio::test]
async fn buzzheavier_redirects_rate_limits_and_gone_files() {
    let app = Router::new().route(
        "/{id}/download",
        get(|Path(id): Path<String>, headers: HeaderMap| async move {
            assert_eq!(headers.get("hx-request").unwrap(), "true");
            assert!(headers.get("referer").is_some());
            match id.as_str() {
                "ok" => (StatusCode::NO_CONTENT, [("hx-redirect", "/dl/ok.bin")]).into_response(),
                "busy" => (StatusCode::TOO_MANY_REQUESTS, [("retry-after", "7")]).into_response(),
                // Cloudflare's check, as it answered a request it scored as
                // no browser's (2026-11-07), and its rate limit, which
                // carries a check of its own.
                "checked" => (
                    StatusCode::FORBIDDEN,
                    [("cf-mitigated", "challenge")],
                    "<title>Just a moment...</title><script>window._cf_chl_opt = {cType: 'managed'};</script>",
                )
                    .into_response(),
                "limited" => (
                    StatusCode::TOO_MANY_REQUESTS,
                    [("cf-mitigated", "challenge"), ("retry-after", "9")],
                    "<script>window._cf_chl_opt = {cType: 'interactive'};</script>",
                )
                    .into_response(),
                _ => StatusCode::NO_CONTENT.into_response(),
            }
        }),
    );
    let base = serve(app).await;
    let cfg = config(&base);
    let (http, tokens) = (http(), Tokens::default());
    let cx = context(&http, &cfg, &tokens);

    let e = buzzheavier::resolve(&cx, "https://buzzheavier.com/ok")
        .await
        .unwrap();
    assert_eq!(e[0].url, format!("{base}/dl/ok.bin"));
    assert_eq!(
        e[0].headers.get("Referer").map(String::as_str),
        Some("https://buzzheavier.com/ok")
    );
    assert!(matches!(
        buzzheavier::resolve(&cx, "https://buzzheavier.com/busy").await,
        Err(ResolveError::Wait { seconds: 7, .. })
    ));
    assert!(matches!(
        buzzheavier::resolve(&cx, "https://buzzheavier.com/gone").await,
        Err(ResolveError::NeedsUser(..))
    ));
    match buzzheavier::resolve(&cx, "https://buzzheavier.com/checked").await {
        Err(ResolveError::NeedsUser(Need::Check, m)) => {
            assert!(m.contains("(Cloudflare's, managed)"), "{m}");
        }
        other => panic!("a check a browser passes, got {other:?}"),
    }
    assert!(matches!(
        buzzheavier::resolve(&cx, "https://buzzheavier.com/limited").await,
        Err(ResolveError::Wait { seconds: 9, .. })
    ));
}

#[tokio::test]
async fn buzzheavier_look_identifies_named_gone_and_unknown_files() {
    let app = Router::new()
        .route(
            "/{id}",
            get(|Path(id): Path<String>| async move {
                match id.as_str() {
                    "titled" => (
                        [(axum::http::header::CONTENT_TYPE, "text/html")],
                        "<title>Example.Set.part3.rar</title>",
                    )
                        .into_response(),
                    "gonepage" => StatusCode::NOT_FOUND.into_response(),
                    _ => (
                        [(axum::http::header::CONTENT_TYPE, "text/html")],
                        "<title>Buzzheavier</title>",
                    )
                        .into_response(),
                }
            }),
        )
        .route(
            "/{id}/download",
            get(|Path(id): Path<String>| async move {
                match id.as_str() {
                    "gonedl" => StatusCode::GONE.into_response(),
                    "redir" => (
                        StatusCode::NO_CONTENT,
                        [("hx-redirect", "/dl/Example.Set.part4.rar")],
                    )
                        .into_response(),
                    _ => StatusCode::NO_CONTENT.into_response(),
                }
            }),
        );
    let base = serve(app).await;
    let cfg = config(&base);
    let (http, tokens) = (http(), Tokens::default());
    let cx = context(&http, &cfg, &tokens);

    match buzzheavier::look(&cx, "https://buzzheavier.com/titled").await {
        Look::Found(p) => assert_eq!(p.name, "Example.Set.part3.rar"),
        other => panic!("expected Found from title, got {other:?}"),
    }
    match buzzheavier::look(&cx, "https://buzzheavier.com/redir").await {
        Look::Found(p) => assert_eq!(p.name, "Example.Set.part4.rar"),
        other => panic!("expected Found from redirect, got {other:?}"),
    }
    assert!(matches!(
        buzzheavier::look(&cx, "https://buzzheavier.com/gonepage").await,
        Look::Gone(_)
    ));
    assert!(matches!(
        buzzheavier::look(&cx, "https://buzzheavier.com/gonedl").await,
        Look::Gone(_)
    ));
    assert_eq!(
        buzzheavier::look(&cx, "https://buzzheavier.com/opaque").await,
        Look::Unknown
    );
}

/// A rate limit that carries a check of its own, on any site, is a wait
/// for the host rather than a box for a person (plan PASS-07).
#[tokio::test]
async fn a_rate_limit_dressed_as_a_check_is_a_wait() {
    let app = Router::new().route(
        "/limited.bin",
        get(|| async {
            (
                StatusCode::TOO_MANY_REQUESTS,
                [("cf-mitigated", "challenge"), ("retry-after", "9")],
                "<script>window._cf_chl_opt = {cType: 'interactive'};</script>",
            )
        }),
    );
    let base = serve(app).await;
    let cfg = config(&base);
    let (http, tokens) = (http(), Tokens::default());
    let cx = context(&http, &cfg, &tokens);
    assert!(matches!(
        generic::resolve(&cx, &format!("{base}/limited.bin")).await,
        Err(ResolveError::Wait { seconds: 9, .. })
    ));
}

#[tokio::test]
async fn onefichier_api_key_and_free_mode() {
    let app = Router::new()
        .route(
            "/v1/download/get_token.cgi",
            post(|headers: HeaderMap, Json(body): Json<Value>| async move {
                assert_eq!(headers.get("authorization").unwrap(), "Bearer key");
                assert_eq!(body["url"], "https://1fichier.com/?abc");
                Json(json!({"status": "OK", "url": "https://a-1.1fichier.com/c123"}))
            }),
        )
        .route(
            "/check_links.pl",
            post(|Form(form): Form<HashMap<String, String>>| async move {
                let link = form["links[]"].clone();
                assert!(!link.contains("af="), "the affiliate parameter is dropped");
                if link.contains("gone") {
                    format!("{link};;;NOT FOUND\n")
                } else if link.contains("named") {
                    format!("{link};Archive.part1.rar;4294967296\n")
                } else {
                    // The checker sometimes says nothing of a link.
                    String::new()
                }
            }),
        )
        .route(
            "/",
            post(|Query(q): Query<HashMap<String, String>>, Form(form): Form<HashMap<String, String>>| async move {
                assert_eq!(form.get("dl_no_ssl").map(String::as_str), Some("on"));
                assert!(!q.contains_key("af"), "the affiliate parameter is dropped");
                if q.contains_key("ready") {
                    r#"<a href="https://a-2.1fichier.com/p456" class="ok btn-general btn-orange">Download</a>"#
                } else if q.contains_key("deleted") {
                    "<h1>File not found</h1>"
                } else if q.contains_key("later") {
                    "You must wait 4 minutes between downloads"
                } else {
                    "<form>captcha</form>"
                }
            }),
        );
    let base = serve(app).await;
    let mut cfg = config(&base);
    let (http, tokens) = (http(), Tokens::default());
    let cx = context(&http, &cfg, &tokens);

    let e = onefichier::resolve(&cx, &format!("{base}/?ready&af=99"))
        .await
        .unwrap();
    assert_eq!(e[0].url, "https://a-2.1fichier.com/p456");
    assert_eq!(
        onefichier::resolve(&cx, &format!("{base}/?later")).await,
        Err(ResolveError::Wait {
            seconds: 245,
            message: "1fichier free cooldown".into()
        })
    );
    assert!(matches!(
        onefichier::resolve(&cx, &format!("{base}/?abc")).await,
        Err(ResolveError::NeedsUser(..))
    ));
    // A deleted file fails without its page, whether the checker or the
    // page says so.
    let gone = Err(ResolveError::gone("1fichier: the file was deleted"));
    assert_eq!(
        onefichier::resolve(&cx, &format!("{base}/?gone&af=1")).await,
        gone
    );
    assert_eq!(
        onefichier::resolve(&cx, &format!("{base}/?deleted")).await,
        gone
    );
    assert_eq!(
        onefichier::look(&cx, &format!("{base}/?named&af=1"))
            .await
            .found(),
        Some(Probed {
            name: "Archive.part1.rar".into(),
            size: Some(4_294_967_296),
            checksum: None,
        })
    );
    assert_eq!(
        onefichier::look(&cx, &format!("{base}/?gone"))
            .await
            .found(),
        None
    );

    cfg.accounts.insert("1fichier_key".into(), "key".into());
    let cx = context(&http, &cfg, &tokens);
    let e = onefichier::resolve(&cx, "https://1fichier.com/?abc&af=1")
        .await
        .unwrap();
    assert_eq!(e[0].url, "https://a-1.1fichier.com/c123");
}

#[tokio::test]
async fn rapidgator_logs_in_once_and_relogs_after_errors() {
    let logins = Arc::new(AtomicUsize::new(0));
    let counter = logins.clone();
    let app = Router::new()
        .route(
            "/api/v2/user/login",
            get(move |Query(q): Query<HashMap<String, String>>| {
                counter.fetch_add(1, Ordering::SeqCst);
                async move {
                    assert_eq!((q["login"].as_str(), q["password"].as_str()), ("me", "pw"));
                    Json(json!({"status": 200, "response": {"token": "t1"}}))
                }
            }),
        )
        .route(
            "/api/v2/file/download",
            get(|Query(q): Query<HashMap<String, String>>| async move {
                assert_eq!(q["token"], "t1");
                if q["file_id"].starts_with("0") {
                    Json(json!({"status": 404, "details": "File not found"}))
                } else {
                    Json(json!({"status": 200, "response": {"download_url": "https://dl.rapidgator.example/f"}}))
                }
            }),
        );
    let base = serve(app).await;
    let mut cfg = config(&base);
    let (http, tokens) = (http(), Tokens::default());
    {
        let cx = context(&http, &cfg, &tokens);
        assert!(
            matches!(rapidgator::resolve(&cx, "https://rapidgator.net/file/x").await, Err(ResolveError::NeedsUser(_, m)) if m == FREE_ON_PAGE),
            "without the account, its page's free download"
        );
    }
    cfg.accounts.insert("rapidgator_user".into(), "me".into());
    cfg.accounts.insert("rapidgator_pass".into(), "pw".into());
    let cx = context(&http, &cfg, &tokens);
    let good =
        "https://rapidgator.net/file/abcdefabcdefabcdefabcdefabcdefab/archive.part1.rar.html";
    let e = rapidgator::resolve(&cx, good).await.unwrap();
    assert_eq!(e[0].url, "https://dl.rapidgator.example/f");
    assert_eq!(
        e[0].name.as_deref(),
        Some("archive.part1.rar"),
        "the page's .html is no part of the file's name"
    );
    rapidgator::resolve(&cx, good).await.unwrap();
    assert_eq!(logins.load(Ordering::SeqCst), 1);
    assert!(
        matches!(rapidgator::resolve(&cx, "https://rapidgator.net/folder/1").await, Err(ResolveError::Failed(m)) if m.contains("not a file link"))
    );
    assert_eq!(
        logins.load(Ordering::SeqCst),
        1,
        "a link that names no file costs no login"
    );
    let missing = "https://rapidgator.net/file/0bcdefabcdefabcdefabcdefabcdefab";
    assert_eq!(
        rapidgator::resolve(&cx, missing).await,
        Err(ResolveError::failed("rapidgator: File not found"))
    );
    rapidgator::resolve(&cx, good).await.unwrap();
    assert_eq!(logins.load(Ordering::SeqCst), 2, "an error drops the token");
}

/// A session that ran out is logged into again, once, before the download
/// is asked for again.
#[tokio::test]
async fn rapidgator_logs_in_again_when_its_session_ran_out() {
    let logins = Arc::new(AtomicUsize::new(0));
    let counter = logins.clone();
    let app = Router::new()
        .route(
            "/api/v2/user/login",
            get(move || {
                let n = counter.fetch_add(1, Ordering::SeqCst) + 1;
                async move { Json(json!({"status": 200, "response": {"token": format!("t{n}")}})) }
            }),
        )
        .route(
            "/api/v2/file/download",
            get(|Query(q): Query<HashMap<String, String>>| async move {
                if q["token"] == "t1" {
                    Json(json!({"status": 401, "details": "Session not exist"}))
                } else {
                    Json(json!({"status": 200, "response": {"download_url": "https://dl.rapidgator.example/f"}}))
                }
            }),
        );
    let base = serve(app).await;
    let mut cfg = config(&base);
    cfg.accounts.insert("rapidgator_user".into(), "me".into());
    cfg.accounts.insert("rapidgator_pass".into(), "pw".into());
    let (http, tokens) = (http(), Tokens::default());
    *tokens.rapidgator.lock().unwrap() = Some("t1".into());
    logins.store(1, Ordering::SeqCst);
    let cx = context(&http, &cfg, &tokens);
    let good = "https://rapidgator.net/file/abcdefabcdefabcdefabcdefabcdefab";
    let e = rapidgator::resolve(&cx, good).await.unwrap();
    assert_eq!(e[0].url, "https://dl.rapidgator.example/f");
    assert_eq!(logins.load(Ordering::SeqCst), 2, "one new login");
}

/// A host API that answers with a gateway's error page is the host's
/// passing trouble: waited out or tried again, never a failed mirror.
#[tokio::test]
async fn an_api_answering_an_error_page_is_tried_again() {
    for (status, waits) in [(503u16, true), (502, false)] {
        let app = Router::new().fallback(move || async move {
            (
                StatusCode::from_u16(status).unwrap(),
                [("content-type", "text/html")],
                "<html><body>Bad gateway</body></html>",
            )
        });
        let base = serve(app).await;
        let mut cfg = config(&base);
        for (k, v) in [
            ("gofile_token", "t"),
            ("nitroflare_user", "me"),
            ("nitroflare_key", "k"),
            ("rapidgator_user", "me"),
            ("rapidgator_pass", "pw"),
            ("1fichier_key", "k"),
        ] {
            cfg.accounts.insert(k.into(), v.into());
        }
        let (http, tokens) = (http(), Tokens::default());
        let cx = context(&http, &cfg, &tokens);
        let links = [
            "https://gofile.io/d/abc123",
            "https://nitroflare.com/view/ABC123",
            "https://rapidgator.net/file/abcdefabcdefabcdefabcdefabcdefab",
            "https://pixeldrain.com/u/abc123",
            "https://pixeldrain.com/l/abc123",
        ];
        for link in links {
            let got = resolve(&cx, link).await;
            let ok = match &got {
                Err(ResolveError::Wait { .. }) => waits,
                Err(ResolveError::Network(_)) => !waits,
                _ => false,
            };
            assert!(ok, "{link} answering {status}: {got:?}");
        }
    }
}

#[tokio::test]
async fn nitroflare_premium_link() {
    let app = Router::new().route(
        "/api/v2/getDownloadLink",
        get(|Query(q): Query<HashMap<String, String>>| async move {
            assert_eq!((q["user"].as_str(), q["premiumKey"].as_str(), q["file"].as_str()), ("me", "k", "ABC123"));
            Json(json!({"type": "success", "result": {"url": "https://dl.nitro.example/f", "name": "n.zip", "size": "42"}}))
        }),
    );
    let base = serve(app).await;
    let mut cfg = config(&base);
    cfg.accounts.insert("nitroflare_user".into(), "me".into());
    cfg.accounts.insert("nitroflare_key".into(), "k".into());
    let (http, tokens) = (http(), Tokens::default());
    let cx = context(&http, &cfg, &tokens);
    let e = nitroflare::resolve(&cx, "https://nitroflare.com/view/ABC123/n.zip")
        .await
        .unwrap();
    assert_eq!(
        (e[0].url.as_str(), e[0].name.as_deref(), e[0].size),
        ("https://dl.nitro.example/f", Some("n.zip"), Some(42))
    );
}

#[tokio::test]
async fn generic_links_and_probes() {
    let app = Router::new()
        .route(
            "/post.html",
            get(|headers: HeaderMap| async move {
                assert!(!headers.contains_key("range"));
                let body = format!(
                    "{}<a href='https://pixeldrain.com/u/abc'>file</a>",
                    " ".repeat(70_000)
                );
                ([("content-type", "text/html")], body)
            }),
        )
        .route(
            "/file/data.bin",
            get(|| async {
                (
                    [("content-md5", "AAAAAAAAAAAAAAAAAAAAAA==")],
                    vec![7u8; 300],
                )
            }),
        )
        .route(
            "/nohead/data.bin",
            get(|headers: HeaderMap| async move {
                // Resolving after a rejected HEAD asks for one byte. A
                // general lookup starts with a 64 KiB range instead.
                let range = headers.get("range").unwrap();
                assert!(range == "bytes=0-0" || range == "bytes=0-65535");
                (
                    StatusCode::PARTIAL_CONTENT,
                    [("content-range", "bytes 0-0/999")],
                    vec![1u8],
                )
            })
            .head(|| async { StatusCode::METHOD_NOT_ALLOWED }),
        )
        .route(
            "/stall/data.bin",
            get(|headers: HeaderMap| async move {
                assert_eq!(headers.get("range").unwrap(), "bytes=0-0");
                (
                    StatusCode::PARTIAL_CONTENT,
                    [("content-range", "bytes 0-0/999")],
                    vec![1u8],
                )
            })
            .head(|| async {
                // Never answers HEAD, like transfer.it.
                tokio::time::sleep(std::time::Duration::from_secs(5)).await;
                StatusCode::OK
            }),
        )
        .route(
            "/page",
            get(|| async {
                (
                    [("content-type", "text/html")],
                    "<title>Download big.part2.rar - Host</title>",
                )
            }),
        )
        .route(
            "/hidden",
            get(|| async {
                (
                    StatusCode::PARTIAL_CONTENT,
                    [
                        ("content-disposition", "attachment; filename=\"same.bin\""),
                        ("content-range", "bytes 0-65535/500000"),
                        // Of these 16 bytes only, so not the file's.
                        ("content-md5", "AAAAAAAAAAAAAAAAAAAAAA=="),
                        (
                            "repr-digest",
                            "sha-256=:AQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQE=:",
                        ),
                    ],
                    vec![0u8; 16],
                )
            }),
        );
    let base = serve(app).await;
    let cfg = config(&base);
    let (http, tokens) = (http(), Tokens::default());
    let cx = context(&http, &cfg, &tokens);

    let page = generic::look(&cx, &format!("{base}/post.html")).await;
    assert!(matches!(page,Look::Page{links,..} if links==["https://pixeldrain.com/u/abc"]));
    let e = generic::resolve(&cx, &format!("{base}/file/data.bin"))
        .await
        .unwrap();
    assert_eq!(
        (e[0].name.as_deref(), e[0].size),
        (Some("data.bin"), Some(300))
    );
    assert_eq!(
        e[0].checksum,
        Checksum::from_hex(Algo::Md5, &"0".repeat(32))
    );
    let e = generic::resolve(&cx, &format!("{base}/nohead/data.bin"))
        .await
        .unwrap();
    assert_eq!(e[0].size, Some(999));
    // A host that never answers HEAD still gets its chance: the stalled HEAD
    // times out and the same ranged GET is sent instead.
    let client: Client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_millis(300))
        .build()
        .unwrap()
        .into();
    let quick = Http {
        no_redirect: client.clone(),
        client,
        ..Http::new(None, "").unwrap()
    };
    let stall_cx = context(&quick, &cfg, &tokens);
    let e = generic::resolve(&stall_cx, &format!("{base}/stall/data.bin"))
        .await
        .unwrap();
    assert_eq!(
        (e[0].name.as_deref(), e[0].size),
        (Some("data.bin"), Some(999))
    );
    assert!(matches!(
        generic::resolve(&cx, &format!("{base}/page")).await,
        Err(ResolveError::NeedsUser(..))
    ));

    assert_eq!(
        generic::probe(&cx, &format!("{base}/hidden")).await,
        Some(Probed {
            name: "same.bin".into(),
            size: Some(500_000),
            checksum: Checksum::from_hex(Algo::Sha256, &"01".repeat(32)),
        })
    );
    assert_eq!(
        generic::probe(&cx, &format!("{base}/page")).await,
        Some(Probed {
            name: "big.part2.rar".into(),
            size: None,
            checksum: None,
        })
    );
    assert_eq!(generic::probe(&cx, &format!("{base}/missing")).await, None);
    // A file's page the host answers 404 for is gone, not unknown; a file
    // that answers is not.
    assert!(matches!(
        generic::look(&cx, &format!("{base}/missing")).await,
        Look::Gone(_)
    ));
    assert!(matches!(
        generic::look(&cx, &format!("{base}/nohead/data.bin")).await,
        Look::Found(Probed {
            size: Some(999),
            ..
        })
    ));
}

#[tokio::test]
async fn fileguard_solves_the_proof_of_work_and_lists_links() {
    use base64::{Engine as _, engine::general_purpose::STANDARD};
    use sha2::Digest;

    let salt = "cc348abfe0f7d4fded4b8dba?expires=1792121341";
    let number = 13_186u64;
    let challenge = {
        let mut hash = sha2::Sha256::new();
        hash.update(salt.as_bytes());
        hash.update(number.to_string().as_bytes());
        to_hex(&hash.finalize())
    };
    let solved_html = r#"
        <div class="folder-title"><h1>Example Set</h1></div>
        <div class="link-group" data-host="1fichier.com">
          <a class="target-link" href="https://1fichier.com/?a1b2c3d4e5f6g7h8i9j0&amp;af=12345">1fichier</a>
        </div>
        <div class="link-group" data-host="pixeldrain.com">
          <a class="target-link" href="https://pixeldrain.com/u/AbCd1234">pixeldrain</a>
        </div>"#;
    let challenge_route = challenge.clone();
    let challenge_post = challenge.clone();
    // The gate's form, its widget fetching the challenge from `challenge_url`
    // (none: the widget does not say).
    let gate = |challenge_url: Option<&'static str>| {
        let widget = challenge_url
            .map(|url| format!(r#"<altcha-widget challengeurl="{url}" hidelogo></altcha-widget>"#))
            .unwrap_or_default();
        let html = format!(
            r#"<form method="post" action="/vault/abc/1fichier">
                 <input type="hidden" name="csrf_token" value="tok-1">
                 {widget}
               </form>"#
        );
        move || {
            let html = html.clone();
            async move { ([("content-type", "text/html")], html) }
        }
    };
    let sha1 = || async {
        Json(json!({
            "algorithm": "SHA-1",
            "challenge": "00".repeat(20),
            "maxNumber": 10u64,
            "salt": "s",
            "signature": "sig",
        }))
    };
    let app = Router::new()
        .route(
            "/vault/abc/1fichier",
            // The challenge where the page's widget says, not where
            // fileguard.cc has it today.
            get(gate(Some("/pow/challenge?v=1&amp;b=2"))).post(
                move |Form(form): Form<HashMap<String, String>>| {
                    let challenge = challenge_post.clone();
                    async move {
                        assert_eq!(form.get("csrf_token").map(String::as_str), Some("tok-1"));
                        let raw = STANDARD.decode(form.get("altcha").unwrap()).unwrap();
                        let solved: Value = serde_json::from_slice(&raw).unwrap();
                        assert_eq!(solved["number"].as_u64(), Some(13_186));
                        assert_eq!(solved["challenge"].as_str(), Some(challenge.as_str()));
                        ([("content-type", "text/html")], solved_html)
                    }
                },
            ),
        )
        .route(
            "/pow/challenge",
            get(move |Query(q): Query<HashMap<String, String>>| {
                let challenge = challenge_route.clone();
                async move {
                    assert_eq!(
                        (
                            q.get("v").map(String::as_str),
                            q.get("b").map(String::as_str)
                        ),
                        (Some("1"), Some("2"))
                    );
                    Json(json!({
                        "algorithm": "SHA-256",
                        "challenge": challenge,
                        "maxNumber": 180_000u64,
                        "salt": "cc348abfe0f7d4fded4b8dba?expires=1792121341",
                        "signature": "sig",
                    }))
                }
            }),
        )
        .route("/vault/sha1", get(gate(Some("/pow/sha1"))))
        .route("/pow/sha1", get(sha1))
        .route("/vault/check", get(gate(Some("/pow/check"))))
        .route(
            "/pow/check",
            get(|| async {
                (
                    [("content-type", "text/html")],
                    "<html>Checking your browser</html>",
                )
            }),
        )
        // A page whose widget does not say: fileguard.cc's own address.
        .route("/vault/plain", get(gate(None)))
        .route("/altcha_challenge.php", get(sha1))
        // A session that passed this vault's gate before: the links, no form.
        .route(
            "/vault/open/mega",
            get(move || async move { ([("content-type", "text/html")], solved_html) }),
        )
        // A solve refused, as a burst of them is.
        .route(
            "/vault/busy",
            get(gate(Some("/pow/challenge?v=1&amp;b=2")))
                .post(|| async { (StatusCode::FORBIDDEN, "Forbidden") }),
        );
    let base = serve(app).await;
    let cfg = config(&base);
    let (http, tokens) = (http(), Tokens::default());
    let cx = context(&http, &cfg, &tokens);

    let found = fileguard::unwrap(&cx, &format!("{base}/vault/abc/1fichier"))
        .await
        .unwrap();
    assert_eq!(found.title.as_deref(), Some("Example Set"));
    // One link per host: one file, every host a mirror.
    let file = &found.files[..];
    assert_eq!(file.len(), 1);
    assert_eq!(
        (file[0].url.as_str(), file[0].name.as_deref()),
        ("https://1fichier.com/?a1b2c3d4e5f6g7h8i9j0&af=12345", None)
    );
    assert_eq!(file[0].mirrors, ["https://pixeldrain.com/u/AbCd1234"]);

    // A page that shows its links already is read as it is.
    let open = fileguard::unwrap(&cx, &format!("{base}/vault/open/mega"))
        .await
        .unwrap();
    assert_eq!(open, found);

    let err = fileguard::unwrap(&cx, &format!("{base}/vault/busy"))
        .await
        .unwrap_err();
    assert!(
        matches!(&err, ResolveError::Network(m) if m.contains("refused the solve (HTTP 403)")),
        "worth another try, not a page for a person: {err:?}"
    );

    let err = fileguard::unwrap(&cx, &format!("{base}/vault/gone"))
        .await
        .unwrap_err();
    assert!(
        matches!(&err, ResolveError::Failed(m) if m.contains("404")),
        "{err:?}"
    );

    // What Haul cannot solve, a person in a browser still can.
    for (vault, says) in [
        ("sha1", "uses SHA-1"),
        ("check", "without its proof-of-work challenge"),
        ("plain", "uses SHA-1"),
    ] {
        let err = fileguard::unwrap(&cx, &format!("{base}/vault/{vault}"))
            .await
            .unwrap_err();
        assert!(
            matches!(&err, ResolveError::NeedsUser(_, m) if m.contains(says)),
            "{vault}: {err:?}"
        );
    }
}

#[tokio::test]
async fn filecrypt_dlc_links_become_entries() {
    use aes::cipher::{BlockModeEncrypt, KeyIvInit, block_padding::NoPadding};
    use base64::engine::general_purpose::STANDARD;

    let (key, iv) = (b"cb99b5cbc24db398", b"9bc24cb995cb8db3");
    let encrypt = |key: &[u8], iv: &[u8], plain: &[u8]| {
        let mut buf = plain.to_vec();
        buf.resize(plain.len().div_ceil(16) * 16, 0);
        let len = buf.len();
        cbc::Encryptor::<aes::Aes128>::new_from_slices(key, iv)
            .unwrap()
            .encrypt_padded::<NoPadding>(&mut buf, len)
            .unwrap()
            .to_vec()
    };
    let e = |s: &str| STANDARD.encode(s);
    let xml = format!(
        r#"<dlc><header/><content><package name="{}"><file><url>{}</url><filename>{}</filename></file><file><url>{}</url></file><file><url>{}</url><filename>{}</filename></file></package></content></dlc>"#,
        e("My Package"),
        e("https://host.example/f/abc"),
        e("abc.part1.rar"),
        e("https://other.example/x.zip"),
        e("https://third.example/d/abc"),
        e("n.A."),
    );
    let empty_xml = format!(
        r#"<dlc><header/><content><package name="{}"/></content></dlc>"#,
        e("My Package"),
    );
    let file_key = *b"0123456789abcdef";
    let wrap = |xml: String| {
        let body = STANDARD.encode(encrypt(
            &file_key,
            &file_key,
            STANDARD.encode(xml).as_bytes(),
        ));
        format!("{body}{}", "K".repeat(88)).into_bytes()
    };
    let dlc: Vec<u8> = wrap(xml);
    let empty: Vec<u8> = wrap(empty_xml);
    let rc = STANDARD.encode(encrypt(key, iv, &file_key));

    let app = Router::new()
        .route(
            "/DLC/abc123.dlc",
            get(move || {
                let dlc = dlc.clone();
                async move { dlc }
            }),
        )
        .route(
            "/DLC/empty.dlc",
            get(move || {
                let empty = empty.clone();
                async move { empty }
            }),
        )
        .route(
            "/DLC/unlisted.dlc",
            // An id the solved page did not hand out: a container of nothing.
            get(|| async { "" }),
        )
        .route(
            "/DLC/gate.dlc",
            // A wrong id: the host answers its page rather than a container.
            get(|| async {
                (
                    [("content-type", "text/html")],
                    "<html><title>Please solve the captcha</title></html>",
                )
            }),
        )
        .route(
            "/dlc",
            get(
                move |Query(q): Query<HashMap<String, String>>, headers: HeaderMap| {
                    let rc = rc.clone();
                    async move {
                        // Reached through the key service's own route.
                        assert_eq!(
                            headers.get("user-agent").and_then(|v| v.to_str().ok()),
                            Some("key-service-agent")
                        );
                        assert_eq!(q.get("srcType").map(String::as_str), Some("dlc"));
                        assert_eq!(q.get("data").map(String::len), Some(88));
                        format!("<rc>{rc}</rc>")
                    }
                },
            ),
        );
    let base = serve(app).await;
    let cfg = config(&base);
    let (http, tokens) = (http(), Tokens::default());
    let key_service = Http::new(None, "key-service-agent").unwrap();
    let cx = Cx {
        http: &http,
        cfg: &cfg,
        tokens: &tokens,
        key_service: &key_service,
    };

    let found = filecrypt::unwrap(&cx, &format!("{base}/DLC/abc123.dlc"))
        .await
        .unwrap();
    assert_eq!(found.title.as_deref(), Some("My Package"));
    let entries = found.files;
    assert!(entries.iter().all(|e| e.deferred));
    assert_eq!(entries[0].package.as_deref(), Some("My Package"));
    assert_eq!(
        entries
            .iter()
            .map(|e| (e.url.as_str(), e.name.as_deref()))
            .collect::<Vec<_>>(),
        [
            ("https://host.example/f/abc", Some("abc.part1.rar")),
            ("https://other.example/x.zip", Some("x.zip")),
            // "n.A." is the container's way of saying the name is unknown.
            ("https://third.example/d/abc", None),
        ]
    );

    let err = filecrypt::unwrap(&cx, &format!("{base}/DLC/empty.dlc"))
        .await
        .unwrap_err();
    assert!(
        matches!(&err, ResolveError::Failed(m) if m.contains("no links")),
        "{err:?}"
    );

    let err = filecrypt::unwrap(&cx, &format!("{base}/DLC/unlisted.dlc"))
        .await
        .unwrap_err();
    assert!(
        matches!(&err, ResolveError::Failed(m) if m.contains("empty .dlc")),
        "{err:?}"
    );

    let err = filecrypt::unwrap(&cx, &format!("{base}/DLC/gate.dlc"))
        .await
        .unwrap_err();
    assert!(
        matches!(&err, ResolveError::NeedsUser(_, m) if m.contains("web page")),
        "{err:?}"
    );

    let err = filecrypt::unwrap(&cx, &format!("{base}/Link/abc.html"))
        .await
        .unwrap_err();
    assert!(
        matches!(&err, ResolveError::NeedsUser(_, m) if m.contains(".dlc")),
        "{err:?}"
    );
}

/// filecrypt.cc's checkbox, as its page and widget ask for it: a probe id,
/// a challenge for what the widget's checks found, a SHA-1 proof of work and
/// the report of a person's click; the solved page's Click'n'Load data holds
/// the links.
#[tokio::test]
async fn filecrypt_answers_its_checkbox() {
    use aes::cipher::{BlockModeEncrypt, KeyIvInit, block_padding::NoPadding};
    use base64::engine::general_purpose::STANDARD;
    use sha1::{Digest, Sha1};

    let key = *b"6229761275967424";
    let jk: String = key.iter().map(|b| format!("{b:02x}")).collect();
    let plain = b"https://host.example/f/abc.part1.rar\r\nhttps://other.example/d/xyz\r\n";
    let mut buf = plain.to_vec();
    buf.resize(plain.len().div_ceil(16) * 16, 0);
    let len = buf.len();
    let crypted = STANDARD.encode(
        cbc::Encryptor::<aes::Aes128>::new_from_slices(&key, &key)
            .unwrap()
            .encrypt_padded::<NoPadding>(&mut buf, len)
            .unwrap(),
    );
    let solved = format!(
        r#"<h2>My &amp; Example</h2><form onsubmit="try {{ CNLPOP('5E55537ED1', '{jk}', '{crypted}', 'My Example - filecrypt.cc'); }} catch(e){{}}">"#
    );
    let gate = |base: &str| {
        format!(
            r#"<h2>Security Check</h2><form id="cform"><div class="pow-captcha" id="pow-captcha" data-state="idle"
                 data-session="/captchasession/S1.json" data-worker="/js/w.js"
                 data-px="{base}/px-down,{base}/px">
               <input type="hidden" name="pow_id" value=""></div>
               <!-- <input type="password" name="password" id="p4assw0rt"> --></form>"#
        )
    };
    let sessions = Arc::new(AtomicUsize::new(0));
    let app = {
        let (solved, sessions) = (solved.clone(), sessions.clone());
        Router::new()
            .route("/404.html", get(|| async { "<h2>Not Found</h2>" }))
            .route(
                "/Container/{page}",
                get({
                    let solved = solved.clone();
                    move |Path(page): Path<String>, headers: HeaderMap| {
                        let solved = solved.clone();
                        async move {
                            let host = headers["host"].to_str().unwrap().to_string();
                            match page.as_str() {
                                "open.html" | "refuse.html" | "dlc.html" => gate(&format!("http://{host}")),
                                // A session that passed the gate before.
                                "seen.html" => solved,
                                "locked.html" => r#"<input type="password" name="password">"#.into(),
                                "plain.html" => "<p>Maintenance</p>".into(),
                                "puzzle.html" => r#"<div id="puzzle-captcha"></div><script src="https://cdn.cutcaptcha.net/captcha/abc123.js"></script>"#.into(),
                                // How it may turn away a client it refuses.
                                "sent-away.html" => {
                                    return axum::response::Redirect::to("/404.html").into_response();
                                }
                                _ => return StatusCode::NOT_FOUND.into_response(),
                            }
                            .into_response()
                        }
                    }
                })
                .post({
                    let solved = solved.clone();
                    move |Path(page): Path<String>, Form(f): Form<HashMap<String, String>>| {
                        let solved = solved.clone();
                        async move {
                            assert_eq!(f["pow_id"], "C1");
                            assert_eq!(f["pow_x"], "2.0.63.W10=");
                            assert_eq!(f["pow_pauses"], "0");
                            assert!(f["pow_elapsed"].parse::<u64>().unwrap() >= 1);
                            let digest = Sha1::digest(format!("c0ffee:{}", f["pow_nonce"]));
                            assert!(digest[0] == 0 && digest[1] >> 4 == 0, "12 zero bits");
                            let report = filecrypt::decode_report(&f["pow_data"]);
                            assert!(report["moves"].as_u64().unwrap() > 0);
                            assert_eq!(report["ui"], true);
                            assert_eq!(report["workerData"]["userAgent"], "test-agent");
                            match page.as_str() {
                                "open.html" => solved,
                                "dlc.html" => r#"<h2>Dlc Only</h2><button onclick="DownloadDLC(this.getAttribute('data-Oft'));" data-Oft="unlisted">"#.into(),
                                _ => format!("<h2>Security Check</h2>{}", r#"<div id="pow-captcha" data-session="/captchasession/S1.json">"#),
                            }
                        }
                    }
                }),
            )
            .route(
                "/captchasession/S1.json",
                post(move |headers: HeaderMap, Form(f): Form<HashMap<String, String>>| {
                    let sessions = sessions.clone();
                    async move {
                        sessions.fetch_add(1, Ordering::SeqCst);
                        assert!(headers["referer"].to_str().unwrap().contains("/Container/"));
                        assert_eq!(f["pow_x"], "2.0.63.W10=");
                        assert_eq!(f["pow_y"], "probe-id", "the probe that answered");
                        assert!(!f["pow_yn"].is_empty() && !f["tz"].is_empty());
                        assert_eq!(f["wt"], "0");
                        Json(json!({"success": true, "autosolve": false,
                            "challenge": {"id": "C1", "challenge": "c0ffee", "difficulty": 12}}))
                    }
                }),
            )
            .route(
                "/px",
                get(|Query(q): Query<HashMap<String, String>>| async move {
                    assert!(!q["t"].is_empty());
                    Json(json!({"ok": 1, "cid": "probe-id"}))
                }),
            )
            .route("/px-down", get(|| async { StatusCode::BAD_GATEWAY }))
            .route("/DLC/unlisted.dlc", get(|| async { "" }))
    };
    let base = serve(app).await;
    let cfg = config(&base);
    let (http, tokens) = (http(), Tokens::default());
    let cx = context(&http, &cfg, &tokens);

    let found = filecrypt::unwrap(&cx, "https://filecrypt.cc/Container/open.html")
        .await
        .unwrap();
    assert_eq!(found.title.as_deref(), Some("My & Example"));
    assert_eq!(found.files.len(), 1, "one file, on two hosts");
    assert_eq!(found.files[0].url, "https://host.example/f/abc.part1.rar");
    assert_eq!(found.files[0].mirrors, ["https://other.example/d/xyz"]);
    assert_eq!(found.files[0].name.as_deref(), Some("abc.part1.rar"));
    assert!(found.files[0].deferred);
    assert_eq!(sessions.load(Ordering::SeqCst), 1);

    // A page that shows the links already needs no solve.
    let found = filecrypt::unwrap(&cx, "https://www.filecrypt.cc/Container/seen.html")
        .await
        .unwrap();
    assert_eq!(found.files.len(), 1);
    assert_eq!(sessions.load(Ordering::SeqCst), 1);

    // A solved page without Click'n'Load data: its .dlc.
    let err = filecrypt::unwrap(&cx, "https://filecrypt.cc/Container/dlc.html")
        .await
        .unwrap_err();
    assert!(
        matches!(&err, ResolveError::Failed(m) if m.contains("empty .dlc")),
        "{err:?}"
    );

    for (page, says) in [
        ("refuse.html", "turned Haul's answer"),
        ("locked.html", "password"),
        ("plain.html", "shows a gate only a browser gets past"),
        (
            "puzzle.html",
            "gate only a browser gets past (a CutCaptcha puzzle)",
        ),
    ] {
        let err = filecrypt::unwrap(&cx, &format!("https://filecrypt.cc/Container/{page}"))
            .await
            .unwrap_err();
        assert!(
            matches!(&err, ResolveError::NeedsUser(_, m) if m.contains(says)),
            "{page}: {err:?}"
        );
    }
    let err = filecrypt::unwrap(&cx, "https://filecrypt.cc/Container/gone.html")
        .await
        .unwrap_err();
    assert!(
        matches!(&err, ResolveError::Failed(m) if m.contains("Not Found") && m.contains("refusing")),
        "{err:?}"
    );
    let err = filecrypt::unwrap(&cx, "https://filecrypt.cc/Container/sent-away.html")
        .await
        .unwrap_err();
    assert!(
        matches!(&err, ResolveError::Failed(m) if m.contains("Not Found")),
        "sent to its 404 page: {err:?}"
    );
}

/// Pages may come compressed; a file's size and bytes are asked for as
/// stored, since resuming counts them.
#[tokio::test]
async fn files_are_asked_for_uncompressed() {
    let app = Router::new().route(
        "/f/data.bin",
        get(|headers: HeaderMap| async move {
            let encoding = headers.get("accept-encoding").and_then(|v| v.to_str().ok());
            assert_eq!(encoding, Some("identity"));
            ([("content-length", "4")], "data")
        }),
    );
    let base = serve(app).await;
    let cfg = config(&base);
    let (http, tokens) = (http(), Tokens::default());
    let cx = context(&http, &cfg, &tokens);
    let e = generic::resolve(&cx, &format!("{base}/f/data.bin"))
        .await
        .unwrap();
    assert_eq!(e[0].size, Some(4));
    assert!(
        generic::probe(&cx, &format!("{base}/f/data.bin"))
            .await
            .is_some()
    );
}

#[tokio::test]
async fn vikingfile_checks_the_file_then_wants_a_person() {
    let calls = Arc::new(AtomicUsize::new(0));
    let seen = calls.clone();
    let app = Router::new().route(
        "/api/check-file",
        post(
            move |Form(form): Form<HashMap<String, String>>| async move {
                // The first request meets a burst limit.
                if seen.fetch_add(1, Ordering::SeqCst) == 0 {
                    return (StatusCode::TOO_MANY_REQUESTS, [("retry-after", "1")]).into_response();
                }
                let hash = form["hash"].clone();
                Json(match hash.as_str() {
                    "AbCdE12345" => json!([{
                        "exist": true, "hash": hash, "name": "big.rar", "size": 5_320_312_809_u64
                    }]),
                    _ => json!([{ "exist": false, "hash": hash }]),
                })
                .into_response()
            },
        ),
    );
    let base = serve(app).await;
    let cfg = config(&base);
    let (http, tokens) = (http(), Tokens::default());
    let cx = context(&http, &cfg, &tokens);

    let probed = look(&cx, "https://vikingfile.com/f/AbCdE12345")
        .await
        .found()
        .unwrap();
    assert_eq!(
        (probed.name.as_str(), probed.size),
        ("big.rar", Some(5_320_312_809))
    );
    assert_eq!(calls.load(Ordering::SeqCst), 2, "asked again after the 429");
    let spaced = tokens
        .vikingfile_next
        .lock()
        .await
        .expect("the next lookup is spaced");
    assert!(
        spaced > std::time::Instant::now(),
        "the next lookup waits its turn"
    );
    assert!(matches!(
        resolve(&cx, "https://vik1ngf1le.online/f/AbCdE12345").await,
        Err(ResolveError::NeedsUser(..))
    ));
    assert!(matches!(
        look(&cx, "https://vikingfile.com/f/gone").await,
        Look::Gone(_)
    ));
    assert!(matches!(
        resolve(&cx, "https://vikingfile.com/f/gone").await,
        Err(ResolveError::Gone(m)) if m.contains("deleted")
    ));
}

#[tokio::test]
async fn vikingfile_batches_lookups_by_hash() {
    let calls = Arc::new(AtomicUsize::new(0));
    let c = calls.clone();
    let app = Router::new().route(
        "/api/check-file",
        post(move |body: String| {
            c.fetch_add(1, Ordering::SeqCst);
            async move {
                assert!(body.contains("hash%5B%5D=HashOne111"), "{body}");
                assert!(body.contains("hash%5B%5D=HashTwo222"), "{body}");
                assert!(body.contains("hash%5B%5D=HashMiss33"), "{body}");
                // Returned out of order with HashMiss33 omitted.
                Json(json!([
                    { "hash": "HashTwo222", "exist": false },
                    { "hash": "HashOne111", "exist": true, "name": "Example.part1.rar", "size": 5000 }
                ]))
            }
        }),
    );
    let base = serve(app).await;
    let cfg = config(&base);
    let (http, tokens) = (http(), Tokens::default());
    let cx = context(&http, &cfg, &tokens);

    let got = vikingfile::look_batch(
        &cx,
        &[
            "https://vikingfile.com/f/HashOne111",
            "https://vik1ngf1le.online/f/HashTwo222",
            "https://vikingfile.com/f/HashMiss33",
        ],
    )
    .await;
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        got[0],
        Some(Look::Found(Probed {
            name: "Example.part1.rar".into(),
            size: Some(5000),
            checksum: None,
        }))
    );
    assert!(matches!(got[1], Some(Look::Gone(_))));
    assert_eq!(got[2], None);
}

#[tokio::test]
async fn mirrored_lists_one_file_on_every_host_that_took_it() {
    let app = Router::new()
        .route(
            "/files/{id}/",
            get(|Path(id): Path<String>, Query(q): Query<HashMap<String, String>>| async move {
                assert_eq!(id, "9EC6E16F");
                if q.contains_key("hash") {
                    // The links page: its script asks for the hosts' table.
                    return r#"<script>ajaxRequest.open("GET", "/mirstats.php?uid=9EC6E16F&amp;tmpID=t", true);</script>"#.to_string();
                }
                r#"<h1>You have requested the file <span>R.part1.rar</span></h1>
                   <a href="https://www.mirrored.to/files/9EC6E16F/?hash=b8bd&amp;dl=0">Click to view the download links</a>"#
                    .to_string()
            }),
        )
        .route(
            "/mirstats.php",
            get(|Query(q): Query<HashMap<String, String>>| async move {
                assert_eq!(q.get("tmpID").map(String::as_str), Some("t"));
                r#"<table><tr><td><img alt="GoFileIo"></td><td><a href="/getlink/9EC6E16F/1/?hid=a&amp;tid=b">Download</a></td></tr>
                   <tr><td><img alt="OneFichier"></td><td><a href="/getlink/9EC6E16F/2/?hid=c&amp;tid=b">Download</a></td></tr>
                   <tr><td><img alt="TurboBit"></td><td>Not Available</td></tr></table>"#
            }),
        )
        .route(
            "/getlink/{id}/{n}/",
            get(|Path((_, n)): Path<(String, u32)>| async move {
                let link = match n {
                    1 => "https://gofile.io/d/Ab12CdEf",
                    _ => "https://1fichier.com/?abc123",
                };
                format!(r#"<code>{link}</code><button data-clipboard-text="{link}">Copy</button>"#)
            }),
        );
    let base = serve(app).await;
    let cfg = config(&base);
    let (http, tokens) = (http(), Tokens::default());
    let cx = context(&http, &cfg, &tokens);
    let url = "https://www.mirrored.to/files/9EC6E16F/";
    assert!(wraps(url));
    assert_eq!(wrapper_key(url), "mirrored.to/9EC6E16F");
    let found = unwrap(&cx, url).await.unwrap();
    assert_eq!(found.title.as_deref(), Some("R.part1.rar"));
    assert_eq!(found.files.len(), 1);
    let file = &found.files[0];
    assert_eq!(
        (
            file.name.as_deref(),
            file.url.as_str(),
            file.mirrors.as_slice()
        ),
        (
            Some("R.part1.rar"),
            "https://gofile.io/d/Ab12CdEf",
            ["https://1fichier.com/?abc123".to_string()].as_slice()
        )
    );
}

#[tokio::test]
async fn mega_names_and_decrypts_a_file_without_megatools() {
    use aes::cipher::{BlockModeEncrypt, KeyIvInit, block_padding::NoPadding};
    use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};

    // A link's key: the AES key is its two halves XORed together.
    let raw: Vec<u8> = (0u8..32).collect();
    let key: Vec<u8> = (0..16).map(|i| raw[i] ^ raw[i + 16]).collect();
    let mut attributes = br#"MEGA{"n":"Archive.part1.rar"}"#.to_vec();
    attributes.resize(attributes.len().div_ceil(16) * 16, 0);
    let len = attributes.len();
    cbc::Encryptor::<aes::Aes128>::new_from_slices(&key, &[0; 16])
        .unwrap()
        .encrypt_padded::<NoPadding>(&mut attributes, len)
        .unwrap();
    let at = URL_SAFE_NO_PAD.encode(&attributes);
    let app = Router::new().route(
        "/cs",
        post(move |Json(body): Json<Value>| {
            let at = at.clone();
            async move {
                assert_eq!(body[0]["a"], "g");
                match body[0]["p"].as_str().unwrap() {
                    "AAAAAAAA" => {
                        Json(json!([{"s": 4096, "at": at, "g": "https://gfs.example/dl/x"}]))
                    }
                    "GONEGONE" => Json(json!([-9])),
                    _ => Json(json!(-3)),
                }
            }
        }),
    );
    let base = serve(app).await;
    let cfg = config(&base);
    let (http, tokens) = (http(), Tokens::default());
    let cx = context(&http, &cfg, &tokens);
    let link_key = URL_SAFE_NO_PAD.encode(&raw);
    let e = mega::resolve(&cx, &format!("https://mega.nz/file/AAAAAAAA#{link_key}"))
        .await
        .unwrap();
    assert_eq!(e[0].url, "https://gfs.example/dl/x");
    assert_eq!(e[0].name.as_deref(), Some("Archive.part1.rar"));
    assert_eq!(e[0].size, Some(4096));
    assert!(e[0].decrypt.is_some());
    assert_eq!(
        mega::look(&cx, &format!("https://mega.nz/#!AAAAAAAA!{link_key}"))
            .await
            .found(),
        Some(Probed {
            name: "Archive.part1.rar".into(),
            size: Some(4096),
            checksum: None,
        })
    );
    assert_eq!(
        mega::resolve(&cx, &format!("https://mega.nz/file/GONEGONE#{link_key}")).await,
        Err(ResolveError::gone("mega: the file was deleted"))
    );
    assert!(matches!(
        mega::resolve(&cx, &format!("https://mega.nz/file/BUSYBUSY#{link_key}")).await,
        Err(ResolveError::Wait { .. })
    ));
}

#[tokio::test]
async fn mega_lists_a_folder_and_downloads_its_files() {
    use aes::cipher::{
        BlockCipherEncrypt, BlockModeEncrypt, KeyInit, KeyIvInit, block_padding::NoPadding,
    };
    use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};

    let master = *b"folder-master-k!";
    // A node's key as the folder listing holds it: encrypted with the
    // folder's key, block by block.
    let wrap = |key: &[u8]| {
        let aes = aes::Aes128::new_from_slice(&master).unwrap();
        let mut out = key.to_vec();
        for chunk in out.chunks_mut(16) {
            let mut block = aes::Block::try_from(&*chunk).unwrap();
            aes.encrypt_block(&mut block);
            chunk.copy_from_slice(&block);
        }
        format!("owner:{}", URL_SAFE_NO_PAD.encode(out))
    };
    let attributes = |name: &str, key: &[u8]| {
        let mut a = format!(r#"MEGA{{"n":"{name}"}}"#).into_bytes();
        a.resize(a.len().div_ceil(16) * 16, 0);
        let len = a.len();
        cbc::Encryptor::<aes::Aes128>::new_from_slices(key, &[0; 16])
            .unwrap()
            .encrypt_padded::<NoPadding>(&mut a, len)
            .unwrap();
        URL_SAFE_NO_PAD.encode(a)
    };
    let file_key = |seed: u8| -> (Vec<u8>, Vec<u8>) {
        let raw: Vec<u8> = (0..32).map(|i| i ^ seed).collect();
        let aes_key = (0..16).map(|i| raw[i] ^ raw[i + 16]).collect();
        (raw, aes_key)
    };
    let root_key = b"root-folder-key!".to_vec();
    let sub_key = b"sub-folder-key!!".to_vec();
    let (one_raw, one_aes) = file_key(1);
    let (two_raw, two_aes) = file_key(2);
    let nodes = json!({"f": [
        {"h": "ROOTROOT", "p": "", "t": 1, "k": wrap(&root_key), "a": attributes("Example", &root_key)},
        {"h": "FILEONE1", "p": "ROOTROOT", "t": 0, "s": 100, "k": wrap(&one_raw), "a": attributes("R.part1.rar", &one_aes)},
        {"h": "SUBSUB12", "p": "ROOTROOT", "t": 1, "k": wrap(&sub_key), "a": attributes("Extras", &sub_key)},
        {"h": "FILETWO2", "p": "SUBSUB12", "t": 0, "s": 200, "k": wrap(&two_raw), "a": attributes("R.part2.rar", &two_aes)},
    ]});
    let app = Router::new().route(
        "/cs",
        post(move |Query(q): Query<HashMap<String, String>>, Json(body): Json<Value>| {
            let nodes = nodes.clone();
            async move {
                assert_eq!(q.get("n").map(String::as_str), Some("ROOTROOT"), "asked about the folder");
                match body[0]["a"].as_str().unwrap() {
                    "f" => Json(json!([nodes])),
                    "g" => {
                        let h = body[0]["n"].as_str().unwrap();
                        Json(json!([{"s": if h == "FILEONE1" { 100 } else { 200 }, "at": "", "g": format!("https://gfs.example/{h}")}]))
                    }
                    _ => Json(json!([-2])),
                }
            }
        }),
    );
    let base = serve(app).await;
    let cfg = config(&base);
    let (http, tokens) = (http(), Tokens::default());
    let cx = context(&http, &cfg, &tokens);
    let key = URL_SAFE_NO_PAD.encode(master);
    let folder = format!("https://mega.nz/folder/ROOTROOT#{key}");

    // The folder: one row per file, subfolders included, named, sized and
    // packaged under the folder's name, each resolved later by its own link.
    let rows = mega::resolve(&cx, &folder).await.unwrap();
    let mut seen: Vec<(String, String, u64)> = rows
        .iter()
        .map(|e| (e.name.clone().unwrap(), e.url.clone(), e.size.unwrap()))
        .collect();
    seen.sort();
    assert_eq!(
        seen,
        [
            ("R.part1.rar".into(), format!("{folder}/file/FILEONE1"), 100),
            ("R.part2.rar".into(), format!("{folder}/file/FILETWO2"), 200),
        ]
    );
    assert!(
        rows.iter()
            .all(|e| e.deferred && e.package.as_deref() == Some("Example"))
    );

    // A subfolder's link holds only its own files.
    let sub = mega::resolve(&cx, &format!("{folder}/folder/SUBSUB12"))
        .await
        .unwrap();
    assert_eq!(sub.len(), 1);
    assert_eq!(sub[0].name.as_deref(), Some("R.part2.rar"));

    // A file in the folder downloads with its own key.
    let file = mega::resolve(&cx, &format!("{folder}/file/FILEONE1"))
        .await
        .unwrap();
    assert_eq!(file[0].url, "https://gfs.example/FILEONE1");
    assert_eq!(file[0].name.as_deref(), Some("R.part1.rar"));
    assert!(file[0].decrypt.is_some() && !file[0].deferred);
    assert_eq!(
        mega::look(&cx, &format!("{folder}/file/FILETWO2"))
            .await
            .found(),
        Some(Probed {
            name: "R.part2.rar".into(),
            size: Some(200),
            checksum: None,
        })
    );
}

#[tokio::test]
async fn rootz_looks_a_file_up_with_its_pages_token() {
    let app = Router::new()
        .route(
            "/d/{short}",
            get(|Path(short): Path<String>| async move {
                // The token sits escaped in the page's data, as Next.js writes it.
                format!(r#"<script>self.__next_f.push([1,"5:[\"$\",\"$L1a\",null,{{\"shortId\":\"{short}\",\"pageToken\":\"tok-{short}.sig\"}}]"])</script>"#)
            }),
        )
        .route(
            "/api/files/download-by-short",
            get(|Query(q): Query<HashMap<String, String>>, headers: HeaderMap| async move {
                let short = q["shortId"].clone();
                if headers.get("x-page-token").and_then(|v| v.to_str().ok()) != Some(&format!("tok-{short}.sig")) {
                    return Json(json!({"success": false, "error": "Forbidden"}));
                }
                let status = if short == "gone1" { "deleted" } else { "active" };
                Json(json!({"success": true, "data": {
                    "fileName": "R.part1.rar", "size": 5347737664u64, "fileId": "f-uuid-1",
                    "status": status, "downloadAllowed": status == "active", "passwordProtected": false
                }}))
            }),
        );
    let base = serve(app).await;
    let cfg = config(&base);
    let (http, tokens) = (http(), Tokens::default());
    let cx = context(&http, &cfg, &tokens);
    let e = rootz::resolve(&cx, "https://www.rootz.so/d/abc123")
        .await
        .unwrap();
    assert_eq!(
        e[0].url,
        format!("{base}/api/files/proxy-download/f-uuid-1")
    );
    assert_eq!(e[0].name.as_deref(), Some("R.part1.rar"));
    assert_eq!(e[0].size, Some(5_347_737_664));
    assert_eq!(
        rootz::look(&cx, "https://www.rootz.so/d/abc123")
            .await
            .found(),
        Some(Probed {
            name: "R.part1.rar".into(),
            size: Some(5_347_737_664),
            checksum: None,
        })
    );
    assert_eq!(
        rootz::resolve(&cx, "https://www.rootz.so/d/gone1").await,
        Err(ResolveError::gone("rootz: the file was deleted"))
    );
}

#[tokio::test]
async fn transfer_it_lists_with_its_keys_in_clear() {
    use aes::cipher::{BlockModeEncrypt, KeyIvInit, block_padding::NoPadding};
    use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};

    let attributes = |name: &str, key: &[u8]| {
        let mut a = format!(r#"MEGA{{"n":"{name}"}}"#).into_bytes();
        a.resize(a.len().div_ceil(16) * 16, 0);
        let len = a.len();
        cbc::Encryptor::<aes::Aes128>::new_from_slices(key, &[0; 16])
            .unwrap()
            .encrypt_padded::<NoPadding>(&mut a, len)
            .unwrap();
        URL_SAFE_NO_PAD.encode(a)
    };
    let root_key = b"transfer-root-k!".to_vec();
    let raw: Vec<u8> = (0..32).map(|i| i ^ 7).collect();
    let aes_key: Vec<u8> = (0..16).map(|i| raw[i] ^ raw[i + 16]).collect();
    // A transfer's listing hands each node's key in clear.
    let nodes = json!({"f": [
        {"h": "ROOTNODE", "p": "", "t": 1, "k": URL_SAFE_NO_PAD.encode(&root_key), "a": attributes("Transfer", &root_key)},
        {"h": "FILENODE", "p": "ROOTNODE", "t": 0, "s": 1500000000u64, "k": URL_SAFE_NO_PAD.encode(&raw), "a": attributes("Update.rar", &aes_key)},
    ]});
    let app = Router::new().route(
        "/cs",
        post(move |Query(q): Query<HashMap<String, String>>, Json(body): Json<Value>| {
            let nodes = nodes.clone();
            async move {
                assert_eq!(q.get("x").map(String::as_str), Some("AbCdEf123456"), "asked about the transfer");
                match body[0]["a"].as_str().unwrap() {
                    "f" => Json(json!([nodes])),
                    "g" => {
                        assert_eq!(body[0]["n"], "FILENODE");
                        Json(json!([{"s": 1500000000u64, "at": "", "g": "https://gfs.example/dl/x"}]))
                    }
                    _ => Json(json!([-2])),
                }
            }
        }),
    );
    let base = serve(app).await;
    let cfg = config(&base);
    let (http, tokens) = (http(), Tokens::default());
    let cx = context(&http, &cfg, &tokens);
    // One file: the transfer resolves to it at once, decrypted on the way.
    let e = mega::resolve(&cx, "https://transfer.it/t/AbCdEf123456")
        .await
        .unwrap();
    assert_eq!(e.len(), 1);
    assert_eq!(e[0].url, "https://gfs.example/dl/x");
    assert_eq!(e[0].name.as_deref(), Some("Update.rar"));
    assert_eq!(e[0].size, Some(1_500_000_000));
    assert!(e[0].decrypt.is_some() && !e[0].deferred);
    assert_eq!(
        mega::look(&cx, "https://transfer.it/t/AbCdEf123456/FILENODE")
            .await
            .found(),
        Some(Probed {
            name: "Update.rar".into(),
            size: Some(1_500_000_000),
            checksum: None,
        })
    );
}

#[tokio::test]
async fn ddownload_names_the_file_and_leaves_its_wait_to_a_browser() {
    let app = Router::new().route(
        "/{id}",
        get(|Path(id): Path<String>| async move {
            if id == "gone00000000" {
                "<h1>File Not Found</h1>".to_string()
            } else {
                format!(r#"<h2 class="dk-dl-name" title="{id}.part1.rar">{id}.part1.rar</h2>"#)
            }
        }),
    );
    let base = serve(app).await;
    let cfg = config(&base);
    let (http, tokens) = (http(), Tokens::default());
    let cx = context(&http, &cfg, &tokens);
    assert_eq!(
        ddownload::look(&cx, &format!("{base}/b95mf0a361s1"))
            .await
            .found(),
        Some(Probed {
            name: "b95mf0a361s1.part1.rar".into(),
            size: None,
            checksum: None,
        })
    );
    assert!(matches!(
        ddownload::resolve(&cx, &format!("{base}/b95mf0a361s1")).await,
        Err(ResolveError::NeedsUser(..))
    ));
    assert_eq!(
        ddownload::resolve(&cx, &format!("{base}/gone00000000")).await,
        Err(ResolveError::gone("ddownload: the file was deleted"))
    );
    assert_eq!(
        ddownload::look(&cx, &format!("{base}/gone00000000"))
            .await
            .found(),
        None
    );
}

/// Cookies a browser got past a site's check go with Haul's own requests
/// to that site, and to no other, under the browser's user agent, which
/// Cloudflare's clearance holds only with.
#[tokio::test]
async fn a_handed_clearance_goes_with_the_sites_requests() {
    let app = Router::new().route(
        "/page",
        get(|headers: HeaderMap| async move {
            let header = |name: &str| {
                headers
                    .get(name)
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or_default()
                    .to_string()
            };
            format!("{} as {}", header("cookie"), header("user-agent"))
        }),
    );
    let base = serve(app).await;
    let http = http();
    let own = http.user_agent.clone();
    http.add_clearance(
        &format!("{base}/Container/x.html"),
        &["cf_clearance=ok; Path=/; HttpOnly".to_string()],
        Some("Browser/1.0"),
    );
    let sent = |url: String| {
        let client = http.for_page(&url).client;
        async move { client.get(url).send().await.unwrap().text().await.unwrap() }
    };
    assert_eq!(
        sent(format!("{base}/page")).await,
        "cf_clearance=ok as Browser/1.0"
    );
    assert_eq!(http.for_page(&base).user_agent, "Browser/1.0");
    let other = base.replace("127.0.0.1", "localhost");
    assert_eq!(sent(format!("{other}/page")).await, format!(" as {own}"));
}

#[tokio::test]
async fn mediafire_sends_a_page_behind_cloudflares_check_to_a_browser() {
    let app = Router::new()
        .route(
            "/api/1.5/file/get_info.php",
            get(|Query(q): Query<HashMap<String, String>>| async move {
                Json(json!({"response": {"file_info": {
                    "filename": format!("archive.{}.rar", q["quick_key"]),
                    "size": "2147483648",
                    "hash": "ab".repeat(32),
                }}}))
            }),
        )
        .route(
            "/file/{key}",
            get(|Path(key): Path<String>, Query(q): Query<HashMap<String, String>>| async move {
                // A big file's page goes to `?action=check`, Cloudflare's.
                match (key.as_str(), q.get("action").map(String::as_str)) {
                    ("checked111", None) => {
                        (StatusCode::FOUND, [("location", "/file/checked111?action=check")]).into_response()
                    }
                    ("checked111", Some(_)) => (
                        StatusCode::FORBIDDEN,
                        [("cf-mitigated", "challenge")],
                        "<title>Just a moment...</title>",
                    )
                        .into_response(),
                    _ => r#"<a aria-label="Download file" href="https://download.example/x/archive.rar" id="downloadButton">"#
                        .into_response(),
                }
            }),
        );
    let base = serve(app).await;
    let cfg = config(&base);
    let (http, tokens) = (http(), Tokens::default());
    let cx = context(&http, &cfg, &tokens);
    let e = mediafire::resolve(
        &cx,
        "https://www.mediafire.com/file/plain1111/archive.part1.rar/file",
    )
    .await
    .unwrap();
    assert_eq!(e[0].url, "https://download.example/x/archive.rar");
    assert_eq!(e[0].size, Some(2_147_483_648));
    match mediafire::resolve(
        &cx,
        "https://www.mediafire.com/file/checked111/archive.part2.rar/file",
    )
    .await
    {
        Err(ResolveError::NeedsUser(Need::Check, m)) => {
            assert!(m.starts_with("mediafire.com "), "{m}");
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn hosts_with_an_api_for_files_tell_their_size_up_front() {
    assert!(tells_size(
        "https://www.mediafire.com/file/abc12345/archive.part1.rar/file"
    ));
    assert!(tells_size("https://mega.nz/file/AAAAAAAA#abc"));
    assert!(!tells_size("https://site.example/archive.part1.rar"));
}

#[tokio::test]
async fn buzzheavier_gofile_rootz_and_rapidgator_edge_cases() {
    let app = Router::new()
        .route(
            "/abc123/download",
            get(|| async {
                (
                    StatusCode::FOUND,
                    [("hx-redirect", "https://cdn.example/file.rar")],
                )
            }),
        )
        .route("/dead404/download", get(|| async { StatusCode::NOT_FOUND }))
        .route(
            "/contents/missing1",
            get(|| async { Json(json!({ "status": "error-notFound" })) }),
        )
        .route(
            "/contents/busy1",
            get(|| async { Json(json!({ "status": "error-rateLimit" })) }),
        )
        .route(
            "/contents/single1",
            get(|| async {
                Json(json!({
                    "status": "ok",
                    "data": {
                        "type": "file",
                        "name": "Example.rar",
                        "size": 1024,
                        "link": "https://cdn.example/Example.rar"
                    }
                }))
            }),
        )
        .route("/d/gone404", get(|| async { StatusCode::NOT_FOUND }))
        .route(
            "/d/busy429",
            get(|| async { (StatusCode::TOO_MANY_REQUESTS, [("retry-after", "30")]) }),
        )
        .route(
            "/api/v2/user/login",
            get(|| async { Json(json!({ "status": 200, "response": { "token": "tok1" } })) }),
        )
        .route(
            "/api/v2/file/download",
            get(|Query(q): Query<HashMap<String, String>>| async move {
                match q.get("file_id").map(String::as_str) {
                    Some("0123456789ABCDEF0123456789ABCDEF") => Json(json!({
                        "status": 200,
                        "response": { "download_url": "https://cdn.example/up.rar" }
                    })),
                    _ => Json(json!({ "status": 404, "details": "File not found" })),
                }
            }),
        );
    let base = serve(app).await;
    let mut cfg = config(&base);
    cfg.accounts.insert("gofile_token".into(), "tok".into());
    cfg.accounts.insert("rapidgator_user".into(), "u".into());
    cfg.accounts.insert("rapidgator_pass".into(), "p".into());
    let (http, tokens) = (http(), Tokens::default());
    let cx = context(&http, &cfg, &tokens);

    // buzzheavier handles fragments, trailing `/download`, and 404 -> Gone.
    let e = buzzheavier::resolve(&cx, "https://buzzheavier.com/abc123#Archive.part1.rar")
        .await
        .unwrap();
    assert_eq!(e[0].url, "https://cdn.example/file.rar");
    let e = buzzheavier::resolve(&cx, "https://buzzheavier.com/abc123/download")
        .await
        .unwrap();
    assert_eq!(e[0].url, "https://cdn.example/file.rar");
    assert!(matches!(
        buzzheavier::resolve(&cx, "https://buzzheavier.com/dead404").await,
        Err(ResolveError::Gone(_))
    ));

    // gofile handles query/fragment URLs, error-notFound -> Gone, error-rateLimit -> Wait, and direct file nodes.
    assert!(matches!(
        gofile::resolve(&cx, "https://gofile.io/d/missing1?ref=1").await,
        Err(ResolveError::Gone(_))
    ));
    assert!(matches!(
        gofile::resolve(&cx, "https://gofile.io/d/busy1#Archive.rar").await,
        Err(ResolveError::Wait { .. })
    ));
    let single = gofile::resolve(&cx, "https://gofile.io/d/single1")
        .await
        .unwrap();
    assert_eq!(single.len(), 1);
    assert_eq!(single[0].name.as_deref(), Some("Example.rar"));

    // rootz classifies 404 -> Gone and 429 -> Wait before looking for a token.
    assert!(matches!(
        rootz::resolve(&cx, "https://rootz.so/d/gone404").await,
        Err(ResolveError::Gone(_))
    ));
    assert!(matches!(
        rootz::resolve(&cx, "https://rootz.so/d/busy429").await,
        Err(ResolveError::Wait { seconds: 30, .. })
    ));

    // rapidgator accepts uppercase hex ids.
    let up = rapidgator::resolve(
        &cx,
        "https://rapidgator.net/file/0123456789ABCDEF0123456789ABCDEF/Example.rar.html",
    )
    .await
    .unwrap();
    assert_eq!(up[0].url, "https://cdn.example/up.rar");
}

/// The solver's seam into the generic resolver. The stand-in answers like a
/// check whose clearance only a cleared browser pass holds: a 206 only for a
/// request carrying both the clearance cookie and the user agent it was given
/// with. Haul's first ranged GET goes out with its own agent, so it is answered
/// with a decoy cookie instead of the clearance — only `add_clearance` can put
/// the clearance on the browser pass's path. Drop either half of the hand-off
/// and the re-fetch is challenged again, and the resolve escalates to a person
/// instead of returning the file.
#[cfg(feature = "challenge-solver")]
#[tokio::test]
async fn generic_clears_a_check_with_the_solver_and_hands_the_clearance_on() {
    let body = "<html><head><script>location.reload()</script></head></html>";
    let challenged = move |set_cookie: &'static str| {
        (
            StatusCode::FORBIDDEN,
            [
                ("cf-mitigated", "challenge"),
                ("content-type", "text/html; charset=UTF-8"),
                ("set-cookie", set_cookie),
            ],
            body,
        )
    };
    let app = Router::new().route(
        "/seam",
        get(move |headers: HeaderMap| async move {
            let ua = headers
                .get("user-agent")
                .and_then(|value| value.to_str().ok())
                .unwrap_or_default();
            let cookies = headers
                .get("cookie")
                .and_then(|value| value.to_str().ok())
                .unwrap_or_default();
            let chrome = ua.contains("Chrome");
            let cleared = cookies
                .split(';')
                .any(|pair| pair.trim().starts_with("cf_clearance="));
            if chrome && cleared {
                (
                    StatusCode::PARTIAL_CONTENT,
                    [
                        ("content-type", "application/octet-stream"),
                        ("content-range", "bytes 0-0/4096"),
                        ("content-disposition", "attachment; filename=\"seam.bin\""),
                    ],
                    vec![0u8],
                )
                    .into_response()
            } else if chrome {
                challenged("cf_clearance=solver-clearance; Path=/").into_response()
            } else {
                challenged("haul_decoy=1; Path=/").into_response()
            }
        })
        .head(|| async { StatusCode::METHOD_NOT_ALLOWED }),
    );
    let base = serve(app).await;
    let cfg = config(&base);
    let (http, tokens) = (http(), Tokens::default());
    let cx = context(&http, &cfg, &tokens);

    let entries = generic::resolve(&cx, &format!("{base}/seam"))
        .await
        .unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(
        (entries[0].name.as_deref(), entries[0].size),
        (Some("seam.bin"), Some(4096))
    );
}

/// A check the solver cannot clear: every answer is the challenge, reload and
/// all, so its rounds run out and it hands nothing back. The resolve must
/// escalate as it did before the solver — the machine's turn ends with a
/// person's, not with a swallowed check.
#[tokio::test]
async fn generic_escalates_when_the_solver_cannot_clear_a_check() {
    let body = "<html><head><script>location.reload()</script></head></html>";
    let app = Router::new().route(
        "/seam-stuck",
        get(move || async move {
            (
                StatusCode::FORBIDDEN,
                [
                    ("cf-mitigated", "challenge"),
                    ("content-type", "text/html; charset=UTF-8"),
                    ("set-cookie", "cf_clearance=never-enough; Path=/"),
                ],
                body,
            )
        })
        .head(|| async { StatusCode::METHOD_NOT_ALLOWED }),
    );
    let base = serve(app).await;
    let cfg = config(&base);
    let (http, tokens) = (http(), Tokens::default());
    let cx = context(&http, &cfg, &tokens);

    assert!(matches!(
        generic::resolve(&cx, &format!("{base}/seam-stuck")).await,
        Err(ResolveError::NeedsUser(Need::Check, _))
    ));
}

/// A check that asks for a press, not a checkbox: a button standing where
/// the control would be. The page announces itself with an interactiveBegin
/// of its own and reloads from the button's press; the solver must rank the
/// button as the prompt, press it where the check stands — the main document
/// itself, no frame having opened — and let the reload carry the clearance
/// back, the same hand-off a checkbox gets. Drop the button from the ranking
/// or the press from the page realm and the reload never comes, the rounds
/// run out, and the resolve escalates to a person instead of returning the
/// file.
#[cfg(feature = "challenge-solver")]
#[tokio::test]
async fn generic_clears_a_button_prompt_with_the_solver() {
    let body = "<html><head><script>postMessage({ event: 'interactiveBegin' }, '*')</script></head><body><button id='verify'>Verify</button><script>document.getElementById('verify').addEventListener('click', () => location.reload())</script></body></html>";
    let app = Router::new().route(
        "/seam-press",
        get(move |headers: HeaderMap| async move {
            let ua = headers
                .get("user-agent")
                .and_then(|value| value.to_str().ok())
                .unwrap_or_default();
            let cookies = headers
                .get("cookie")
                .and_then(|value| value.to_str().ok())
                .unwrap_or_default();
            let chrome = ua.contains("Chrome");
            let cleared = cookies
                .split(';')
                .any(|pair| pair.trim().starts_with("cf_clearance="));
            if chrome && cleared {
                (
                    StatusCode::PARTIAL_CONTENT,
                    [
                        ("content-type", "application/octet-stream"),
                        ("content-range", "bytes 0-0/4096"),
                        ("content-disposition", "attachment; filename=\"seam.bin\""),
                    ],
                    vec![0u8],
                )
                    .into_response()
            } else {
                (
                    StatusCode::FORBIDDEN,
                    [
                        ("cf-mitigated", "challenge"),
                        ("content-type", "text/html; charset=UTF-8"),
                        ("set-cookie", "cf_clearance=solver-clearance; Path=/"),
                    ],
                    body,
                )
                    .into_response()
            }
        })
        .head(|| async { StatusCode::METHOD_NOT_ALLOWED }),
    );
    let base = serve(app).await;
    let cfg = config(&base);
    let (http, tokens) = (http(), Tokens::default());
    let cx = context(&http, &cfg, &tokens);

    let entries = generic::resolve(&cx, &format!("{base}/seam-press"))
        .await
        .unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(
        (entries[0].name.as_deref(), entries[0].size),
        (Some("seam.bin"), Some(4096))
    );
}

/// A press that never clears: every answer, the first and every reload
/// alike, is the challenge, so the solver presses, is answered as before,
/// and runs out of rounds. The resolve must escalate as it did before the
/// solver — the click bought nothing, and the machine's turn ends with a
/// person's, not with a swallowed check.
#[tokio::test]
async fn generic_escalates_when_a_button_prompt_never_clears() {
    let body = "<html><head><script>postMessage({ event: 'interactiveBegin' }, '*')</script></head><body><button id='verify'>Verify</button><script>document.getElementById('verify').addEventListener('click', () => location.reload())</script></body></html>";
    let app = Router::new().route(
        "/seam-press-stuck",
        get(move || async move {
            (
                StatusCode::FORBIDDEN,
                [
                    ("cf-mitigated", "challenge"),
                    ("content-type", "text/html; charset=UTF-8"),
                    ("set-cookie", "cf_clearance=never-enough; Path=/"),
                ],
                body,
            )
        })
        .head(|| async { StatusCode::METHOD_NOT_ALLOWED }),
    );
    let base = serve(app).await;
    let cfg = config(&base);
    let (http, tokens) = (http(), Tokens::default());
    let cx = context(&http, &cfg, &tokens);

    assert!(matches!(
        generic::resolve(&cx, &format!("{base}/seam-press-stuck")).await,
        Err(ResolveError::NeedsUser(Need::Check, _))
    ));
}

/// The same seam, AWS WAF's shape: the stand-in answers 202
/// `x-amzn-waf-action: challenge` until a request carries the
/// `aws-waf-token` the page's script wrote to `document.cookie`, and only
/// then the file — so the resolve clears only if `challenged` sees the
/// WAF answer, the solver runs its page and returns the token, and
/// `add_clearance` hands it on. Any link dropped and the re-fetch is
/// challenged again, and the resolve escalates to a person.
#[cfg(feature = "challenge-solver")]
#[tokio::test]
async fn generic_clears_an_aws_waf_check_with_the_solver() {
    let body = "<html><head><script>document.cookie = 'aws-waf-token=solver-waf-token; Path=/'; location.reload();</script></head></html>";
    let app = Router::new().route(
        "/seam-waf",
        get(move |headers: HeaderMap| async move {
            let cookies = headers
                .get("cookie")
                .and_then(|value| value.to_str().ok())
                .unwrap_or_default();
            let cleared = cookies
                .split(';')
                .any(|pair| pair.trim().starts_with("aws-waf-token=solver-waf-token"));
            if cleared {
                (
                    StatusCode::PARTIAL_CONTENT,
                    [
                        ("content-type", "application/octet-stream"),
                        ("content-range", "bytes 0-0/4096"),
                        ("content-disposition", "attachment; filename=\"seam.bin\""),
                    ],
                    vec![0u8],
                )
                    .into_response()
            } else {
                (
                    StatusCode::ACCEPTED,
                    [
                        ("x-amzn-waf-action", "challenge"),
                        ("content-type", "text/html; charset=UTF-8"),
                    ],
                    body,
                )
                    .into_response()
            }
        })
        .head(|| async { StatusCode::METHOD_NOT_ALLOWED }),
    );
    let base = serve(app).await;
    let cfg = config(&base);
    let (http, tokens) = (http(), Tokens::default());
    let cx = context(&http, &cfg, &tokens);

    let entries = generic::resolve(&cx, &format!("{base}/seam-waf"))
        .await
        .unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(
        (entries[0].name.as_deref(), entries[0].size),
        (Some("seam.bin"), Some(4096))
    );
}

#[tokio::test]
async fn provider_responses_keep_their_meaning_across_adapters() {
    let app = Router::new()
        .route(
            "/paced.bin",
            get(|| async {
                (
                    StatusCode::TOO_MANY_REQUESTS,
                    [
                        ("cf-mitigated", "challenge"),
                        ("retry-after", "73"),
                        ("content-disposition", "attachment; filename=example.bin"),
                    ],
                    "busy",
                )
            }),
        )
        .route(
            "/captcha",
            get(|| async {
                (
                    StatusCode::METHOD_NOT_ALLOWED,
                    [("x-amzn-waf-action", "captcha")],
                    "",
                )
            }),
        )
        .route(
            "/challenge",
            get(|| async {
                (
                    StatusCode::ACCEPTED,
                    [("x-amzn-waf-action", "challenge")],
                    "",
                )
            }),
        )
        .route(
            "/job.bin",
            get(|| async { (StatusCode::ACCEPTED, "queued") }),
        )
        .route("/empty.bin", get(|| async { StatusCode::NO_CONTENT }))
        .route("/missing.bin", get(|| async { StatusCode::NOT_FOUND }))
        .route(
            "/refused.bin",
            get(|| async { (StatusCode::FORBIDDEN, [("cf-mitigated", "block")], "no") }),
        )
        // Knows no HEAD, and says so with a 404.
        .route(
            "/no-head.bin",
            get(|| async { [("content-type", "application/octet-stream")] })
                .head(|| async { StatusCode::NOT_FOUND }),
        )
        // Its file was there a moment ago.
        .route(
            "/left",
            get(|| async { StatusCode::SERVICE_UNAVAILABLE })
                .head(|| async { [("content-type", "text/html")] }),
        )
        .route(
            "/peek",
            get(|| async {
                (
                    StatusCode::TOO_MANY_REQUESTS,
                    [("retry-after", "45")],
                    "busy",
                )
            })
            .head(|| async { [("content-type", "text/html")] }),
        );
    let base = serve(app).await;
    let cfg = config(&base);
    let (http, tokens) = (http(), Tokens::default());
    let cx = context(&http, &cfg, &tokens);
    let paced = format!("{base}/paced.bin");
    assert!(matches!(
        generic::resolve(&cx, &paced).await,
        Err(ResolveError::Wait { seconds: 73, .. })
    ));
    assert!(matches!(
        generic::page(&cx, &paced).await,
        Err(ResolveError::Wait { seconds: 73, .. })
    ));
    assert!(matches!(generic::look(&cx, &paced).await, Look::Unknown));
    assert!(generic::probe(&cx, &paced).await.is_none());
    assert!(matches!(
        generic::resolve(&cx, &format!("{base}/peek")).await,
        Err(ResolveError::Wait { seconds: 45, .. })
    ));
    for path in ["captcha", "challenge"] {
        let url = format!("{base}/{path}");
        assert!(
            matches!(generic::page(&cx,&url).await,Err(ResolveError::NeedsUser(Need::Check,message)) if message.contains("AWS WAF") && !message.contains("Cloudflare"))
        );
        assert!(generic::probe(&cx, &url).await.is_none());
    }
    for path in ["job.bin", "empty.bin"] {
        let url = format!("{base}/{path}");
        assert!(matches!(
            generic::resolve(&cx, &url).await,
            Err(ResolveError::Network(_))
        ));
        assert!(generic::probe(&cx, &url).await.is_none());
        assert!(matches!(generic::look(&cx, &url).await, Look::Unknown));
    }
    let url = |path: &str| format!("{base}/{path}");
    // A lookup says the file is not there; a download fails for now, and is
    // tried again later.
    assert!(matches!(
        generic::look(&cx, &url("missing.bin")).await,
        Look::Gone(_)
    ));
    for missing in [
        generic::resolve(&cx, &url("missing.bin")).await.map(|_| ()),
        generic::page(&cx, &url("missing.bin")).await.map(|_| ()),
    ] {
        assert!(matches!(missing, Err(ResolveError::Failed(_))));
    }
    // A refusal that names no check is left to a browser, with no solve.
    assert!(matches!(
        generic::resolve(&cx, &url("refused.bin")).await,
        Err(ResolveError::NeedsUser(Need::Page, _))
    ));
    let entries = generic::resolve(&cx, &url("no-head.bin")).await.unwrap();
    assert_eq!(entries[0].name.as_deref(), Some("no-head.bin"));
    assert!(matches!(
        generic::resolve(&cx, &url("left")).await,
        Err(ResolveError::Wait { .. })
    ));
}
