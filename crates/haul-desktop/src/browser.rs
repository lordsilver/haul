//! The in-app browser for hosts that need a person: the user solves the
//! host's page in a window of its own, and when the page starts the download,
//! the app stops it and hands the link (with the page's cookies) to the
//! engine, which downloads it with resume and the usual limits. On a page
//! whose links Haul knows where to find (`handoff.js` has a recipe per host:
//! vikingfile's button, gofile's folder listing, filecrypt's solved page),
//! the window takes them as soon as the page has them, without the download
//! button.
//!
//! With a proxy configured, the window goes through it too, by way of the
//! local bridge, because browser engines cannot pass proxy credentials.
//!
//! A host's page stays on the host's site ([`Stay`]): an ad that sends it
//! elsewhere on a click is sent back, and a window it opens on its own site
//! loads in place, since the window has no tabs to open it in. A wrapper's
//! page is refused other sites before they load. A layer an ad lays over the
//! page to catch the first click is taken off it. The window's menu takes it
//! back to the page it was opened on, should anything still lead it away.
//! The log says what the window did, by item: opened, each page it loaded,
//! what it refused, and closed.
//!
//! Pages passed out of sight go to a full browser where there is one to
//! drive (Edge on Windows, [`chromium`]): Cloudflare Turnstile asks for its
//! box in an embedded WebView2 every time, and passes by itself in Edge.

use std::{
    collections::{BTreeMap, HashMap},
    net::SocketAddr,
    sync::{Arc, LazyLock, Mutex, MutexGuard},
    time::{Duration, Instant},
};

use haul_core::{
    ActivePass, Engine,
    bridge::Bridge,
    engine::PageResult,
    hosts,
    pass_ends::{Closed, Next, Tries},
    paths,
    stay::{self, Go, Keep, SendBack, Stay},
};
use haul_web::Desktop;
use serde_json::json;
use tauri::{
    AppHandle, Manager, Url, WebviewUrl, WebviewWindow, WebviewWindowBuilder, WindowEvent, Wry,
    menu::{Menu, MenuItem, Submenu},
    webview::{DownloadEvent, NewWindowResponse, PageLoadEvent},
};

use crate::{chromium, notify};

struct PassSlot {
    site: String,
    handle: chromium::Handle,
}

pub struct Browser {
    app: AppHandle,
    engine: Engine,
    /// The local bridge to the proxy, started the first time a page needs it.
    bridge: Mutex<Option<Bridge>>,
    /// Pages being passed in a full browser, by item, with each pass's site.
    passes: Arc<Mutex<HashMap<String, PassSlot>>>,
    /// Wakes the pass scheduler immediately when a background pass or interactive
    /// page window closes instead of waiting for a fallback poll timeout.
    pass_ended: Arc<tokio::sync::Notify>,
}

impl Browser {
    pub fn new(app: AppHandle, engine: Engine) -> Self {
        Self {
            app,
            engine,
            bridge: Mutex::new(None),
            passes: Arc::default(),
            pass_ended: Arc::new(tokio::sync::Notify::new()),
        }
    }

    /// Notification triggered whenever a background pass or interactive browser
    /// window finishes closing.
    pub fn pass_ended(&self) -> Arc<tokio::sync::Notify> {
        Arc::clone(&self.pass_ended)
    }

    /// The items whose page a full browser is passing out of sight, paired with
    /// each pass's registered site.
    pub fn passing_out_of_sight(&self) -> Vec<ActivePass> {
        passes(&self.passes)
            .iter()
            .map(|(id, slot)| ActivePass {
                id: id.clone(),
                site: slot.site.clone(),
            })
            .collect()
    }

    /// Stops passing item `id`'s page, its row having gone or stopped
    /// waiting: nobody is asked about it.
    pub fn abandon(&self, id: &str) {
        if let Some(slot) = passes(&self.passes).get(id) {
            tracing::info!(item = %id, "no longer waiting: its page's pass stops");
            slot.handle
                .abandoned
                .store(true, std::sync::atomic::Ordering::Relaxed);
            slot.handle.request_stop();
        }
    }

    /// Stops every pass running out of sight (on app exit or update).
    pub fn stop_all_passes(&self) {
        for slot in passes(&self.passes).values() {
            slot.handle
                .abandoned
                .store(true, std::sync::atomic::Ordering::Relaxed);
            slot.handle.request_stop();
        }
    }

    /// Whether item `id`'s page is open, in a window or a full browser.
    pub fn is_passing(&self, id: &str) -> bool {
        self.app
            .get_webview_window(&format!("browse-{id}"))
            .is_some()
            || passes(&self.passes).contains_key(id)
    }

    /// Whether a person has item `id`'s page before them in Haul's window: on
    /// screen, unlike a page passed out of sight where there is no Edge.
    pub fn person_has_page(&self, id: &str) -> bool {
        self.app
            .get_webview_window(&format!("browse-{id}"))
            .is_some_and(|window| !off_screen(&window))
    }

    /// The bridge's address, pointed at the proxy currently configured.
    /// The local bridge to the proxy `host`'s pages go through, when they go
    /// through one.
    fn bridge_for(&self, host: &str) -> Result<Option<SocketAddr>, String> {
        self.engine
            .proxy_for(host)
            .map(|proxy| self.bridge_to(&proxy))
            .transpose()
    }

    fn bridge_to(&self, proxy: &str) -> Result<SocketAddr, String> {
        let mut slot = haul_core::lock::held(&self.bridge);
        if slot.is_none() {
            let start = || Bridge::start().map_err(|e| format!("proxy bridge: {e}"));
            let bridge = if tokio::runtime::Handle::try_current().is_ok() {
                start()?
            } else {
                tauri::async_runtime::block_on(async { start() })?
            };
            *slot = Some(bridge);
        }
        let bridge = slot.as_ref().expect("started above");
        bridge
            .set_upstream(Some(proxy))
            .map_err(|e| format!("proxy bridge: {e}"))?;
        Ok(bridge.addr())
    }
}

impl Browser {
    /// Opens `url`'s page for item `id` out of sight, for a host whose
    /// check passes by itself ([`hosts::page_passes`]): the link is taken as
    /// usual, and the window comes forward only if the page is still there
    /// after [`SHOW_AFTER`] (plus the time the host's page takes on its own,
    /// [`hosts::page_takes`]), its check wanting a person.
    pub fn pass(&self, id: &str, url: &str) -> Result<(), String> {
        let label = format!("browse-{id}");
        if self.is_passing(id) {
            return Ok(());
        }
        let browsers = chromium::browsers();
        if !browsers.is_empty() {
            return self.pass_in(browsers, id, url);
        }
        let run = self.open(id, url, None, true)?;
        let app = self.app.clone();
        let host = hosts::host_of(url);
        let wait = SHOW_AFTER + hosts::page_takes(url);
        let (engine, id) = (self.engine.clone(), id.to_string());
        if hosts::site_of(url) == "gofile.io" {
            let deadline = Instant::now() + wait;
            tauri::async_runtime::spawn(watch_folder(app, engine, run, label, deadline));
            return Ok(());
        }
        tauri::async_runtime::spawn(async move {
            tokio::time::sleep(wait).await;
            if !engine.page_current(&run) {
                return;
            }
            if let Some(window) = app.get_webview_window(&label) {
                tracing::info!("{host} wants a person for its check");
                let Some(tell) = engine.request_page_help(&run) else {
                    return;
                };
                if tell {
                    if chromium::headless() {
                        // Only "Open here" should create a taskbar button.
                        if off_screen(&window) {
                            let _ = window.close();
                        }
                    } else {
                        bring_forward(&window);
                    }
                    crate::notify_waiting(
                        &app,
                        std::slice::from_ref(&id),
                        &format!("{host} wants you"),
                        "Choose Open here in Haul to continue the check.",
                    );
                } else if off_screen(&window) {
                    // A copied page went instead, and its window with it, or
                    // this was a try of its own and nobody is asked. A window
                    // a person brought forward meanwhile is theirs.
                    let _ = window.close();
                }
            }
        });
        Ok(())
    }

    /// [`Browser::pass`] in a full browser driven over DevTools: the first
    /// of `browsers`, and the other when it keeps closing the page by
    /// itself ([`haul_core::pass_ends`]).
    fn pass_in(&self, browsers: Vec<chromium::Found>, id: &str, url: &str) -> Result<(), String> {
        let host = hosts::host_of(url);
        let site = hosts::site_of(url);
        let proxy = self.bridge_for(&host)?;
        let Some(run) = self.engine.begin_page(id, url) else {
            return Ok(());
        };
        let handle = chromium::Handle::default();
        passes(&self.passes).insert(
            id.to_string(),
            PassSlot {
                site: site.clone(),
                handle: handle.clone(),
            },
        );
        struct PassEntry {
            all: Arc<Mutex<HashMap<String, PassSlot>>>,
            ended: Arc<tokio::sync::Notify>,
            id: String,
            owner: chromium::Handle,
        }
        impl PassEntry {
            fn current(&self) -> bool {
                passes(&self.all)
                    .get(&self.id)
                    .is_some_and(|s| Arc::ptr_eq(&s.handle.stop, &self.owner.stop))
            }
        }
        impl Drop for PassEntry {
            fn drop(&mut self) {
                let mut all = passes(&self.all);
                if all
                    .get(&self.id)
                    .is_some_and(|s| Arc::ptr_eq(&s.handle.stop, &self.owner.stop))
                {
                    all.remove(&self.id);
                }
                drop(all);
                self.ended.notify_one();
            }
        }
        let entry = PassEntry {
            owner: handle.clone(),
            all: self.passes.clone(),
            ended: self.pass_ended.clone(),
            id: id.to_string(),
        };
        let abandoned = handle.abandoned.clone();
        let (app, engine) = (self.app.clone(), self.engine.clone());
        let (id, url) = (id.to_string(), url.to_string());
        // One profile per site, kept: a check passed on one of its pages
        // (Cloudflare's clearance cookie) holds for the next. The other
        // browser keeps one of its own.
        let shot = paths::wants_person_shot(engine.data_dir(), &site);
        let profile_root = paths::pass_profiles(engine.data_dir());
        tauri::async_runtime::spawn(async move {
            let entry = entry;
            // A page that lists links hands them over as they show; Haul
            // keeps those to hosts it knows, which ends the pass.
            let lists = engine.page_lists(&id, &url);
            let take = |s: &chromium::Shown| {
                entry.current()
                    && !handle.stop.load(std::sync::atomic::Ordering::Relaxed)
                    && engine.page_listed(&run, &s.links, &s.text, &s.downloads, s.title.as_deref())
                        > 0
            };
            let names: Vec<&'static str> = browsers.iter().map(|b| b.name).collect();
            // The engine knows the page by its link; the browser goes to
            // its stand-in in stand-in mode.
            let reached = hosts::reach(&url).into_owned();
            // A page on a site Haul has no code for is walked to where it
            // leads, which presses what the other ways would.
            let walk = hosts::walks(&url);
            let scripts = page_scripts(lists, walk);
            let show_after = SHOW_AFTER + hosts::page_takes(&url);
            // On hosts without a recipe, press download buttons at once; on
            // known file hosts with a recipe, engage the universal presser as
            // a fallback after a grace period if the recipe has not handed
            // over the file yet. Never on wrappers, pastes, link listings,
            // walks, or clearance-only passes.
            let press_download_after = (!walk && !engine.takes_clearance(&url))
                .then(|| hosts::press_download_after(&url, lists))
                .flatten();
            // A host's own page may lead to its file elsewhere; any other
            // page shows what it has where it is.
            let keep_to_site = !hosts::page_passes(&url);
            // A page Haul reads itself, once the browser is past the check
            // in front of its site.
            let hand_clearance = !run.is_lookup() && engine.takes_clearance(&url);

            let mut force_offscreen = false;
            let outcome = loop {
                let take_ref: chromium::TakeLinks<'_> = &take;
                let take_links = lists.then_some(take_ref);
                let scripts_ref: &[&str] = &scripts;
                let outcome = run_tries_async(&names, &handle.stop, &id, &url, |browser| {
                    chromium::pass_async(chromium::Pass {
                        exe: &browsers[browser].exe,
                        item: &id,
                        url: &reached,
                        profile_root: profile_root.clone(),
                        proxy,
                        scripts: scripts_ref,
                        show_after,
                        handle: handle.clone(),
                        lookup: run.is_lookup(),
                        take_links,
                        // A page that lists links has shown all it will once it
                        // settles past its checks; a walk tells by itself.
                        ends_settled: lists && !walk,
                        press_download_after,
                        keep_to_site,
                        hand_clearance,
                        walk,
                        force_offscreen,
                    })
                })
                .await;
                if !force_offscreen
                    && chromium::headless()
                    && !handle.stop.load(std::sync::atomic::Ordering::Relaxed)
                    && let Ended::Page(chromium::Outcome::WantsPerson(ref look)) = outcome
                    && hosts::gates::detect(&look.page) == Some(hosts::gates::Gate::Turnstile)
                {
                    tracing::info!(
                        item = %id,
                        "{host} Turnstile did not pass headless; retrying off-screen"
                    );
                    force_offscreen = true;
                    continue;
                }
                break outcome;
            };
            if !engine.page_current(&run)
                || !entry.current()
                || abandoned.load(std::sync::atomic::Ordering::Relaxed)
            {
                return;
            }
            if handle.stop.load(std::sync::atomic::Ordering::Relaxed)
                && !matches!(outcome, Ended::Stopped)
            {
                return;
            }
            match outcome {
                Ended::Page(chromium::Outcome::Files { files, agent, page }) => {
                    let said = PageSaid::Files {
                        files,
                        shown: page,
                        referer: Some(url.clone()),
                        agent,
                    };
                    tell_engine(&app, &engine, &run, said);
                }
                Ended::Page(chromium::Outcome::Named(name)) => {
                    let entry = hosts::Entry {
                        url: url.clone(),
                        name: Some(name),
                        ..Default::default()
                    };
                    let _ = engine.page_files(&run, vec![entry]);
                }
                Ended::Page(chromium::Outcome::Gone(reason)) => {
                    tell_engine(&app, &engine, &run, PageSaid::Gone(reason));
                }
                Ended::Page(chromium::Outcome::Failed(reason)) => {
                    engine.finish_page(&run, PageResult::Failed(&reason));
                }
                Ended::Page(
                    ended
                    @ (chromium::Outcome::Incomplete(_) | chromium::Outcome::NoDirectFiles(_)),
                ) => {
                    tell_expired(&app, &engine, &run, &ended);
                }
                Ended::Page(chromium::Outcome::Later { reason, seconds }) => {
                    tell_engine(&app, &engine, &run, PageSaid::Later { reason, seconds });
                }
                Ended::Page(chromium::Outcome::Cleared { cookies, agent }) => {
                    tracing::info!(item = %id, "{host} let the browser past its check: Haul reads {url} itself");
                    engine.page_cleared(&run, &cookies, agent.as_deref());
                }
                Ended::Page(chromium::Outcome::Listed) => {
                    tracing::info!("took the links {url} shows");
                }
                Ended::Page(chromium::Outcome::LedTo(to)) => {
                    let took = engine.page_led_to(&run, &to);
                    if !took && engine.page_current(&run) {
                        tracing::info!(item = %id, "{url} led back to itself");
                        engine.finish_page(
                            &run,
                            PageResult::Failed(&format!("{host}'s page led back to itself")),
                        );
                    }
                }
                Ended::Page(chromium::Outcome::WalkEnded(end)) => {
                    tracing::info!(item = %id, reason=end.reason, presses=end.presses, "walk ended without a destination");
                    if engine.finish_page(&run, PageResult::Person) == Some(true)
                        && first_ask_in_a_while(&host)
                    {
                        crate::notify_waiting(
                            &app,
                            std::slice::from_ref(&id),
                            &format!("Continue on {host}"),
                            "Haul did not reach the link. Open the page to continue.",
                        );
                    }
                }
                // A paste, or a copied page on trial, has nothing more to
                // give; any other page may want a click on it.
                Ended::Page(chromium::Outcome::Settled)
                    if hosts::is_paste(&url) || engine.is_tentative(&id) =>
                {
                    engine.finish_page(&run, PageResult::Gone(&hosts::lists_nothing(&url)));
                }
                Ended::Page(chromium::Outcome::Settled) => {
                    tracing::info!(item = %id, "{url} passed its check but shows no links Haul takes");
                    if engine.finish_page(&run, PageResult::NeedsClick) == Some(true)
                        && first_ask_in_a_while(&host)
                    {
                        crate::notify_waiting(
                            &app,
                            std::slice::from_ref(&id),
                            &format!("{host} wants you"),
                            "Its page shows no links Haul can use by itself: open it in Haul and go on to them.",
                        );
                    }
                }
                Ended::Page(chromium::Outcome::WantsPerson(look)) => {
                    if let Some(title) = serde_json::from_str::<serde_json::Value>(&look.page)
                        .ok()
                        .and_then(|v| v.get("title")?.as_str().map(str::to_string))
                        && let Some(reason) = engine.page_part_conflict(&run, &title)
                    {
                        tracing::info!(item = %id, "{host}: {reason}");
                        engine.finish_page(&run, PageResult::Failed(&reason));
                        return;
                    }
                    // The gate it shows, when Haul knows it by its marks.
                    let gate = hosts::gates::detect(&look.page);
                    let named = gate.map_or("its check", |g| g.name());
                    tracing::info!(item = %id, page = %look.page, "{host} wants a person for {named}");
                    let Some(told) = engine.finish_page(
                        &run,
                        PageResult::Challenge {
                            gate,
                            puzzle: look.puzzle,
                        },
                    ) else {
                        return;
                    };
                    // The last such page of each site, to see what it asked.
                    if let Some(png) = look.shot {
                        let _ = std::fs::write(&shot, png);
                    }
                    // A puzzle is a picture no retry answers: told at once,
                    // and not passed again on a timer (issue #86).

                    if told && first_ask_in_a_while(&host) {
                        let body = match gate {
                            Some(g) => format!(
                                "It shows {}, which did not pass by itself: open it in Haul, solve it, and the download goes on.",
                                g.name()
                            ),
                            None => "Its check did not pass by itself: open it in Haul, tick the box, and the download goes on.".into(),
                        };
                        crate::notify_waiting(
                            &app,
                            std::slice::from_ref(&id),
                            &format!("{host} wants you"),
                            &body,
                        );
                    }
                }
                ended => match tell_of(ended, abandoned.load(std::sync::atomic::Ordering::Relaxed))
                {
                    Tell::Nothing => {}
                    Tell::WantsPerson => {
                        engine.finish_page(&run, PageResult::Person);
                    }
                    Tell::Failed(reason) => {
                        tracing::warn!(item = %id, "passing {url}: {reason}");
                        engine.finish_page(&run, PageResult::Failed(&reason));
                    }
                    Tell::NotPassed(e) => {
                        tracing::warn!(item = %id, "passing {url}: {e}");
                        engine.finish_page(&run, PageResult::BrowserFailure(&e));
                    }
                },
            }
        });
        Ok(())
    }

    fn open(
        &self,
        id: &str,
        url: &str,
        user_agent: Option<String>,
        quiet: bool,
    ) -> Result<haul_core::engine::PageRun, String> {
        let label = format!("browse-{id}");
        // The engine knows the page by its link; the window goes to its
        // stand-in in stand-in mode, and keeps to that.
        let reached = hosts::reach(url);
        let page: Url = reached.parse().map_err(|e| format!("{url}: {e}"))?;
        let host = hosts::host_of(url);
        // Pages for a proxied host go through the same proxy as its downloads.
        let bridge = self.bridge_for(&host)?;
        let proxied = bridge.is_some();
        // One browser profile per route, so pages opened through the proxy
        // never share cookies or settings with direct ones.
        let profile =
            self.engine
                .data_dir()
                .join("webview")
                .join(if proxied { "proxy" } else { "direct" });
        // A page on a site Haul has no code for (a post that lists links, a
        // paste) leads to other hosts: such a window goes where it will, and
        // the page's script hands over the links it shows.
        let lists = self.engine.page_lists(id, url);
        let keep = if hosts::wraps(url) {
            Keep::Wrapper
        } else if lists {
            Keep::Free
        } else {
            Keep::Host
        };
        let stay = Arc::new(Mutex::new(Stay::new(&reached, keep)));
        let capture = Capture {
            app: self.app.clone(),
            engine: self.engine.clone(),
            id: id.to_string(),
            run: self
                .engine
                .begin_page(id, url)
                .ok_or("page changed before opening")?,
            label: label.clone(),
            user_agent,
            stay: stay.clone(),
        };
        let run = capture.run.clone();
        let on_download = capture.clone();
        let on_handoff = capture.clone();
        let on_navigation = stay.clone();
        let item = id.to_string();
        let (on_load, loaded) = (item.clone(), page.clone());
        let nonce = handoff_nonce();
        let handoff = HANDOFF.replace("__HAUL_NONCE__", &nonce);
        let mut builder = WebviewWindowBuilder::new(&self.app, &label, WebviewUrl::External(page))
            .title(format!("{host}: solve the page to start the download"))
            .menu(page_menu(&self.app, id).map_err(|e| e.to_string())?)
            .inner_size(1100.0, 800.0)
            .data_directory(profile)
            .initialization_script(if hosts::stand_in().is_some() {
                STAND_IN
            } else {
                ""
            })
            .initialization_script(OVERLAYS)
            .initialization_script(if lists { LISTS } else { "" })
            .initialization_script(handoff)
            .on_download(move |_, event| on_download.on_download(event))
            .on_new_window(move |url, _| capture.on_popup(url))
            .on_navigation(move |url| match said(url, Some(&nonce)) {
                Some(Said::Files { files, agent, page }) => {
                    on_handoff.take_files(files, agent, page);
                    false
                }
                Some(Said::Gone(reason)) => {
                    on_handoff.gone(&reason);
                    false
                }
                Some(Said::Failed(reason)) => {
                    on_handoff.failed(&reason);
                    false
                }
                Some(Said::Links(shown)) => {
                    on_handoff.listed(shown);
                    false
                }
                Some(Said::Later { reason, seconds }) => {
                    on_handoff.later(&reason, seconds);
                    false
                }
                None if url.host_str() == Some("haul.invalid") => false,
                None => {
                    let go = lock(&on_navigation).navigating(url.as_str());
                    if go != Go::Let {
                        refused(&item, url.as_str(), go);
                    }
                    go == Go::Let
                }
            })
            .on_page_load(move |window, load| {
                // A page, not a download, is taking the window's place.
                if load.event() != PageLoadEvent::Started {
                    return;
                }
                let url = load.url().as_str();
                if url != "about:blank" {
                    haul_core::debug::emit(
                        "page",
                        json!({ "event": "loads", "id": on_load, "url": url }),
                    );
                }
                if let Some(back) = lock(&stay).landed(url, Instant::now()) {
                    haul_core::debug::emit(
                        "page",
                        json!({ "event": "sent back", "id": on_load, "url": url, "to": back.page }),
                    );
                    send_back(window, back, stay.clone());
                }
            });
        if quiet {
            // On Windows it opens hidden and is moved before it shows: made
            // at a place no screen has, it would go where Windows likes
            // instead, in front of the person. An explicit Open here still
            // brings it forward or creates a normal window.
            builder = builder
                .visible(!cfg!(windows))
                .position(-20000.0, -20000.0)
                .skip_taskbar(true)
                .focused(false);
        }
        if let Some(addr) = bridge {
            builder = builder.proxy_url(format!("socks5://{addr}").parse().expect("valid URL"));
        }
        // Tauri's own arguments, and: a window out of sight still counts as
        // shown (Chromium would otherwise slow an off-screen page's timers);
        // through the proxy, WebRTC cannot reveal the real address. The same
        // for every window of a profile, as WebView2 requires.
        #[cfg(windows)]
        {
            let features = "--disable-features=msWebOOUI,msPdfOOUI,msSmartScreenProtection,\
                            CalculateNativeWinOcclusion";
            builder = builder.additional_browser_args(&if proxied {
                format!("{features} --force-webrtc-ip-handling-policy=disable_non_proxied_udp")
            } else {
                features.to_string()
            });
        }
        let window = builder
            .theme(crate::window_theme(self.engine.theme()))
            .build()
            .map_err(|e| e.to_string())?;
        if quiet && cfg!(windows) {
            let moved = window.set_position(tauri::PhysicalPosition::new(-20_000, -20_000));
            if moved.is_ok() && !chromium::headless() {
                let _ = window.show();
            }
        }
        haul_core::debug::emit(
            "page",
            json!({ "event": "opened", "id": id, "url": url, "quiet": quiet, "keep": format!("{keep:?}") }),
        );
        let (back, reload) = (format!("back-{id}"), format!("reload-{id}"));
        let (on_menu, start) = (window.clone(), loaded);
        window.on_menu_event(move |_, event| {
            let to = if event.id.as_ref() == back.as_str() {
                start.clone()
            } else if event.id.as_ref() == reload.as_str() {
                match on_menu.url() {
                    Ok(url) => url,
                    Err(_) => return,
                }
            } else {
                return;
            };
            let _ = on_menu.navigate(to);
        });
        let closed = id.to_string();
        let pass_ended = self.pass_ended.clone();
        window.on_window_event(move |event| {
            if matches!(event, WindowEvent::Destroyed) {
                haul_core::debug::emit("page", json!({ "event": "closed", "id": closed }));
                pass_ended.notify_one();
            }
        });
        Ok(run)
    }
}

/// The page window's menu: back to the page it was opened on, and the page
/// it shows loaded again.
fn page_menu(app: &AppHandle, id: &str) -> tauri::Result<Menu<Wry>> {
    let back = MenuItem::with_id(
        app,
        format!("back-{id}"),
        "Back to the page",
        true,
        Some("Alt+Home"),
    )?;
    let reload = MenuItem::with_id(app, format!("reload-{id}"), "Reload", true, Some("F5"))?;
    let page = Submenu::with_items(app, "Page", true, &[&back, &reload])?;
    Menu::with_items(app, &[&page])
}

/// Logs a navigation of item `id`'s page window that was refused.
fn refused(id: &str, url: &str, why: Go) {
    let why = match why {
        Go::Ad => "a site a window was sent back from",
        _ => "another site than the wrapper's",
    };
    haul_core::debug::emit(
        "page",
        json!({ "event": "refused", "id": id, "url": url, "why": why }),
    );
}

/// Runs a page's tries asynchronously: `run(browser)` passes it once in
/// browser number `browser` of `names`. One that closes by itself runs again
/// as [`Tries`] says, until the page says something, Haul stops it (`stop`),
/// or the tries are used up.
async fn run_tries_async<F, Fut>(
    names: &[&str],
    stop: &std::sync::atomic::AtomicBool,
    id: &str,
    url: &str,
    mut run: F,
) -> Ended
where
    F: FnMut(usize) -> Fut,
    Fut: std::future::Future<Output = Result<chromium::Outcome, String>>,
{
    let mut tries = Tries::new(names.iter().map(|n| n.to_string()).collect());
    loop {
        let how = match run(tries.browser()).await {
            Ok(chromium::Outcome::Closed(how)) => how,
            Err(e) => Closed::NotStarted(e),
            Ok(said) => return Ended::Page(said),
        };
        // Stopped while it ended some other way: stopped all the same.
        let how = match stop.load(std::sync::atomic::Ordering::Relaxed) {
            true => Closed::Stopped,
            false => how,
        };
        match tries.ended(how) {
            Next::Again { browser } => {
                let name = names[browser];
                let number = tries.number();
                tracing::warn!(item = %id, "passing {url} again, in {name} (try {number})");
                haul_core::debug::emit(
                    "pass",
                    json!({ "event": "again", "id": id, "url": url, "browser": name, "try": number }),
                );
            }
            Next::Stop => return Ended::Stopped,
            Next::NotStarted(e) => return Ended::NotStarted(e),
            Next::Fail(reason) => return Ended::Browser(reason),
            Next::Unreachable(why) => {
                let host = hosts::host_of(url);
                tracing::warn!(item = %id, "{host} did not answer the browser: it waits");
                return Ended::Page(chromium::Outcome::Later {
                    reason: format!("{host}: {why}"),
                    seconds: Some(haul_core::pass_ends::UNREACHABLE_WAIT_SECS),
                });
            }
        }
    }
}

#[cfg(test)]
fn run_tries(
    names: &[&str],
    stop: &std::sync::atomic::AtomicBool,
    id: &str,
    url: &str,
    mut run: impl FnMut(usize) -> Result<chromium::Outcome, String>,
) -> Ended {
    haul_cdp::block_on(run_tries_async(names, stop, id, url, |browser| {
        std::future::ready(run(browser))
    }))
}

/// What the engine is told of a pass that ended without the page's word.
#[derive(Debug, PartialEq)]
enum Tell {
    Nothing,
    /// The page is the person's ([`PageResult::Person`]).
    WantsPerson,
    /// The page failed for now, nobody asked ([`PageResult::Failed`]).
    Failed(String),
    /// The browser never showed it ([`PageResult::BrowserFailure`]).
    NotPassed(String),
}

/// What the engine is told of `ended`, a pass that ended without the page's
/// word; `abandoned` when Haul stopped it because its row went or stopped
/// waiting.
fn tell_of(ended: Ended, abandoned: bool) -> Tell {
    match ended {
        // Told by the page; `run_tries` never lets a close through.
        Ended::Page(_) => Tell::Nothing,
        // Stopped because the row went or stopped waiting: nobody is asked.
        Ended::Stopped if abandoned => Tell::Nothing,
        // Stopped because a person opened the page in Haul's window: theirs
        // now.
        Ended::Stopped => Tell::WantsPerson,
        // The browser kept closing the page by itself: its failure, not the
        // page's, and nobody is asked.
        Ended::Browser(reason) => Tell::Failed(reason),
        Ended::NotStarted(e) => Tell::NotPassed(e),
    }
}

/// How a page's pass ended, its tries told.
#[derive(Debug)]
enum Ended {
    /// With the page's word.
    Page(chromium::Outcome),
    /// Haul stopped it.
    Stopped,
    /// The browser never showed the page on the first try.
    NotStarted(String),
    /// The browser kept closing the page by itself, for this reason.
    Browser(String),
}

impl Desktop for Browser {
    fn debug_inspect(&self) -> serde_json::Value {
        let passes: serde_json::Map<String, serde_json::Value> = passes(&self.passes)
            .iter()
            .map(|(id, slot)| {
                let h = &slot.handle;
                let mut info = haul_core::lock::held(&h.info).clone();
                if let serde_json::Value::Object(o) = &mut info {
                    o.insert(
                        "stopping".into(),
                        h.stop.load(std::sync::atomic::Ordering::Relaxed).into(),
                    );
                    o.insert(
                        "abandoned".into(),
                        h.abandoned
                            .load(std::sync::atomic::Ordering::Relaxed)
                            .into(),
                    );
                }
                (id.clone(), info)
            })
            .collect();
        let windows: Vec<String> = self
            .app
            .webview_windows()
            .into_keys()
            .filter(|label| label.starts_with("browse-"))
            .collect();
        serde_json::json!({
            "edge": chromium::find().map(|p| p.display().to_string()),
            "warm_browsers": chromium::warm_count(),
            "passes_out_of_sight": passes,
            "browse_windows": windows,
        })
    }

    fn debug_page(&self, id: &str, ask: &serde_json::Value) -> Result<serde_json::Value, String> {
        let handle = passes(&self.passes)
            .get(id)
            .map(|slot| slot.handle.clone())
            .ok_or("no page of that item is being passed out of sight")?;
        let what = if let Some(script) = ask["eval"].as_str() {
            chromium::PageAsk::Eval(script.to_string())
        } else if let Some(selector) = ask["click"].as_str() {
            chromium::PageAsk::Click(selector.to_string())
        } else if ask["cookies"].as_bool() == Some(true) {
            chromium::PageAsk::Cookies
        } else {
            chromium::PageAsk::Look
        };
        handle.ask(what)
    }

    fn browse(&self, id: &str, url: &str, user_agent: Option<String>) -> Result<(), String> {
        // Being passed out of sight: that pass stops (its browser never
        // comes on screen), and the page opens here.
        if let Some(slot) = passes(&self.passes).get(id) {
            slot.handle.request_stop();
        }
        if let Some(window) = self.app.get_webview_window(&format!("browse-{id}")) {
            bring_forward(&window);
            let _ = window.set_focus();
            return Ok(());
        }
        self.open(id, url, user_agent, false).map(|_| ())
    }

    fn pick_folder(&self, start: &std::path::Path) -> Option<std::path::PathBuf> {
        crate::dialogs::pick_folder(&self.app, start)
    }

    fn pick_save(&self, start: &std::path::Path, name: &str) -> Option<std::path::PathBuf> {
        crate::dialogs::pick_save(&self.app, start, name)
    }

    /// Tauri's installer installs over this version (`/UPDATE`, which skips
    /// asking to uninstall it first), shows its progress without asking
    /// anything (`/P`), and starts Haul again when done (`/R`). Haul closes
    /// first, as its files are being replaced.
    fn install_update(&self, installer: &std::path::Path) -> Result<(), String> {
        crate::dialogs::run_installer(&self.app, installer, "/P /UPDATE /R")?;
        self.stop_all_passes();
        let app = self.app.clone();
        std::thread::spawn(move || {
            // Long enough for the answer to reach the page.
            std::thread::sleep(std::time::Duration::from_millis(500));
            app.exit(0);
        });
        Ok(())
    }
}

/// What a page told, wherever it was open (passed out of sight, or in
/// Haul's own window): said to the engine the same way by [`tell_engine`].
enum PageSaid {
    /// It handed over files, with the cookies each goes with; or, for a
    /// wrapper's page Haul reads (`shown`), what it holds.
    Files {
        files: Vec<chromium::File>,
        shown: Option<String>,
        referer: Option<String>,
        agent: Option<String>,
    },
    /// Its file is no more.
    Gone(String),
    /// It said something that may not last.
    Failed(String),
    /// It could not hand out its link this time.
    Later {
        reason: String,
        seconds: Option<u64>,
    },
}

/// Tells the engine what page `url` of row `id` said. Answers whether the
/// row has what it waited for, so its page can go.
fn tell_engine(
    app: &AppHandle,
    engine: &Engine,
    run: &haul_core::engine::PageRun,
    said: PageSaid,
) -> bool {
    if !engine.page_current(run) {
        return false;
    }
    match said {
        PageSaid::Files {
            files,
            shown,
            referer,
            agent,
        } => {
            // A wrapper's page Haul finds what it holds in unwraps to that,
            // which starts lookups: tasks, which need the async runtime the
            // caller's thread is outside of.
            if let Some(html) = &shown {
                let shown_count = if tokio::runtime::Handle::try_current().is_ok() {
                    engine.page_shown(run, html)
                } else {
                    tauri::async_runtime::block_on(async { engine.page_shown(run, html) })
                };
                if shown_count > 0 {
                    return true;
                }
            }
            hand_over(
                app,
                engine,
                run,
                files,
                referer.as_deref(),
                agent.as_deref(),
            )
        }
        PageSaid::Gone(reason) => engine.finish_page(run, PageResult::Gone(&reason)).is_some(),
        PageSaid::Failed(reason) => engine
            .finish_page(run, PageResult::Failed(&reason))
            .is_some(),
        PageSaid::Later { reason, seconds } => {
            let told = engine.finish_page(run, PageResult::Later(&reason, seconds));
            let host = hosts::host_of(run.page());
            if told == Some(true) && first_ask_in_a_while(&host) {
                crate::notify_waiting(
                    app,
                    std::slice::from_ref(&run.id().to_string()),
                    &format!("{host} keeps limiting this address"),
                    "Open the page in Haul, or try again later.",
                );
            }
            told.is_some()
        }
    }
}

/// Tells the engine a page ended without handing anything over (`ended`, of
/// [`chromium::expired_pass`]), and the person when it has no try of its own
/// left. Answers whether the engine took it.
fn tell_expired(
    app: &AppHandle,
    engine: &Engine,
    run: &haul_core::engine::PageRun,
    ended: &chromium::Outcome,
) -> bool {
    let told = match ended {
        chromium::Outcome::Incomplete(end) => engine.finish_page(run, PageResult::Incomplete(*end)),
        chromium::Outcome::NoDirectFiles(end) => {
            engine.finish_page(run, PageResult::Later(end.reason(), None))
        }
        _ => None,
    };
    let host = hosts::host_of(run.page());
    if told == Some(true) && first_ask_in_a_while(&host) {
        crate::notify_waiting(
            app,
            std::slice::from_ref(&run.id().to_string()),
            &match ended {
                chromium::Outcome::Incomplete(end) => format!("{host}: {}", end.reason()),
                _ => format!("{host} did not finish loading"),
            },
            "Open the page in Haul to continue.",
        );
    }
    told.is_some()
}

/// What a folder's page shows of its own request, and how many of its
/// scripts its server refused for now (429).
const FOLDER: &str = r#"(() => ({
  folderStage: window.__haulFolderStage,
  handed: !!window.__haulHandoff,
  limited: performance.getEntriesByType("resource").filter((e) =>
    e.initiatorType === "script" && e.responseStatus === 429 && e.name.startsWith(location.origin + "/")).length,
}))()"#;

/// Reads [`FOLDER`] in `window`; nothing when it does not answer soon.
async fn read_folder(window: &WebviewWindow) -> serde_json::Value {
    let (tell, told) = tokio::sync::oneshot::channel();
    let tell = Mutex::new(Some(tell));
    let asked = window.eval_with_callback(FOLDER, move |answer| {
        if let Some(tell) = haul_core::lock::held(&tell).take() {
            let _ = tell.send(answer);
        }
    });
    if asked.is_err() {
        return serde_json::Value::Null;
    }
    match tokio::time::timeout(Duration::from_secs(1), told).await {
        Ok(Ok(answer)) => serde_json::from_str(&answer).unwrap_or_default(),
        _ => serde_json::Value::Null,
    }
}

/// A folder page in a window that lacks scripts its server held back, so it
/// never asks for its folder: when to load it again. The window cannot read
/// how long the server said to wait, as a pass over DevTools can.
#[derive(Default)]
struct HeldScripts {
    seen: u64,
    again_at: Option<Instant>,
}

impl HeldScripts {
    /// Whether to load the page again now, by its latest read.
    fn due(&mut self, read: &serde_json::Value, now: Instant, deadline: Instant) -> bool {
        if read.is_null() {
            return false;
        }
        let limited = read["limited"].as_u64().unwrap_or(0);
        if limited == 0 || read["folderStage"] != "waiting" {
            *self = Self::default();
            return false;
        }
        if limited > self.seen {
            self.seen = limited;
            self.again_at = Some(now + Duration::from_secs(chromium::SCRIPT_WAIT + 1));
        }
        let due = self
            .again_at
            .is_some_and(|at| at <= now && at + chromium::FOLDER_LOADS <= deadline);
        if due {
            *self = Self::default();
        }
        due
    }
}

/// Watches a folder's page opened out of sight in a window until `deadline`,
/// as [`chromium::pass_async`] does one in a full browser: its page is loaded
/// again when its scripts were held back, and its last read says how it
/// ended. A window a person brought forward meanwhile is theirs.
async fn watch_folder(
    app: AppHandle,
    engine: Engine,
    run: haul_core::engine::PageRun,
    label: String,
    deadline: Instant,
) {
    let mut scripts = HeldScripts::default();
    let mut limited = false;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        tokio::time::sleep(left.min(Duration::from_secs(1))).await;
        let Some(window) = app.get_webview_window(&label) else {
            return;
        };
        if !engine.page_current(&run) || !off_screen(&window) {
            return;
        }
        let read = read_folder(&window).await;
        let now = Instant::now();
        if now >= deadline {
            if read["handed"] == true {
                // Its files are on their way to the engine.
                tokio::time::sleep(Duration::from_secs(2)).await;
            }
            if let Some(count) = read["limited"].as_u64() {
                limited = count > 0;
            }
            let ended = chromium::expired_pass(run.page(), &read, 0, limited);
            if off_screen(&window) && tell_expired(&app, &engine, &run, &ended) {
                let _ = window.close();
            }
            return;
        }
        if scripts.due(&read, now, deadline) {
            haul_core::debug::emit(
                "page",
                json!({ "event": "reload", "id": run.id(), "url": run.page(), "why": "scripts limited" }),
            );
            let _ = window.reload();
        }
    }
}

/// Whether to tell the person that `host`'s check wants them: once a minute
/// at most, however many of its pages ask (a page's pastes, say).
fn first_ask_in_a_while(host: &str) -> bool {
    static LAST: LazyLock<Mutex<HashMap<String, Instant>>> = LazyLock::new(Mutex::default);
    let mut last = haul_core::lock::held(&LAST);
    let now = Instant::now();
    if last
        .get(host)
        .is_some_and(|at| now.duration_since(*at) < Duration::from_secs(60))
    {
        return false;
    }
    last.insert(host.to_string(), now);
    true
}

/// Takes the layers ads lay over a page off it (see the script).
const OVERLAYS: &str = include_str!("overlays.js");

/// Hands Haul the link a host's page receives (see the script).
const HANDOFF: &str = include_str!("handoff.js");
/// Tells `handoff.js` the page lists links, to hand over as they show.
const LISTS: &str = "window.__haulLists = true;";
/// Tells `handoff.js` the pass walks the page ([`chromium::Pass::walk`]),
/// which presses and tells when it is over by itself.
const WALKS: &str = "window.__haulWalks = true;";
/// Tells `handoff.js` that `<site>.localhost` stands for `<site>`
/// ([`hosts::reach`]).
const STAND_IN: &str = "window.__haulStandIn = true;";

/// The scripts a page passed out of sight runs before its own: the flags
/// for `handoff.js` (stand-in mode, a page that lists links, a walk), then
/// the two scripts.
pub(crate) fn page_scripts(lists: bool, walk: bool) -> Vec<&'static str> {
    let flags = [
        (hosts::stand_in().is_some(), STAND_IN),
        (lists, LISTS),
        (walk, WALKS),
    ];
    flags
        .into_iter()
        .filter_map(|(on, flag)| on.then_some(flag))
        .chain([OVERLAYS, HANDOFF])
        .collect()
}

/// How long a page opened out of sight gets to pass its check by itself.
/// Passes that work take 10 to 15 seconds, more on a slow line; a page that
/// shows all it has sooner ends its pass then.
const SHOW_AFTER: Duration = Duration::from_secs(30);

/// Whether a window is still where a page passed out of sight opens.
fn off_screen(window: &WebviewWindow) -> bool {
    window.outer_position().is_ok_and(|p| p.x < -10_000)
}

/// Brings a window opened out of sight onto the screen; one already there
/// stays where it is.
fn bring_forward(window: &WebviewWindow) {
    if off_screen(window) {
        let _ = window.center();
        let _ = window.set_skip_taskbar(false);
    }
    let _ = window.show();
    let _ = window.request_user_attention(Some(tauri::UserAttentionType::Informational));
}

/// One file the hand-off script sends.
#[derive(Debug, PartialEq, serde::Deserialize)]
struct Handed {
    url: String,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    size: Option<u64>,
    #[serde(default)]
    body: Option<String>,
}

/// What the hand-off script says, as a link to `haul.invalid` it sends the
/// window to.
#[derive(Debug, PartialEq)]
enum Said {
    /// A host's files (one, or a folder's) and the window's user agent,
    /// which the downloads then use too; on a wrapper's page Haul's own code
    /// reads, the parts of it that code reads. Only http(s) links count; a
    /// message with none is none.
    Files {
        files: Vec<(Url, Handed)>,
        agent: Option<String>,
        page: Option<String>,
    },
    /// The page says its file is gone.
    Gone(String),
    /// The page says something that may not last, as in a pass over DevTools
    /// ([`chromium::Outcome::Failed`]).
    Failed(String),
    /// The page could not hand out its link this time, and how long it says
    /// its host limits this address, if it does.
    Later {
        reason: String,
        seconds: Option<u64>,
    },
    /// What a page that lists links shows.
    Links(chromium::Shown),
}

/// Per-window random nonce bound into `handoff.js` so untrusted page scripts
/// cannot forge `https://haul.invalid/...` navigations in WebView mode.
fn handoff_nonce() -> String {
    use std::{
        collections::hash_map::RandomState,
        hash::{BuildHasher, Hasher},
    };
    let a = RandomState::new().build_hasher().finish();
    let b = RandomState::new().build_hasher().finish();
    format!("{a:016x}{b:016x}")
}

/// The hand-off script's message, when `url` is one.
fn said(url: &Url, nonce: Option<&str>) -> Option<Said> {
    if url.host_str() != Some("haul.invalid") {
        return None;
    }
    let pair = |key: &str| {
        url.query_pairs()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.into_owned())
            .filter(|v| !v.is_empty())
    };
    if let Some(expected) = nonce
        && pair("_n").as_deref() != Some(expected)
    {
        return None;
    }
    let reason = || pair("reason").unwrap_or_else(|| "the page says the file was deleted".into());
    let list = |key: &str| -> Vec<String> {
        pair(key)
            .and_then(|v| serde_json::from_str(&v).ok())
            .unwrap_or_default()
    };
    match url.path() {
        "/take" => {
            let sent: Vec<Handed> = serde_json::from_str(&pair("files")?).ok()?;
            let files: Vec<(Url, Handed)> = sent
                .into_iter()
                .filter_map(|f| {
                    let link: Url = f.url.parse().ok()?;
                    matches!(link.scheme(), "http" | "https").then_some((link, f))
                })
                .collect();
            (!files.is_empty()).then(|| Said::Files {
                files,
                agent: pair("agent"),
                page: pair("page"),
            })
        }
        "/gone" => Some(Said::Gone(reason())),
        "/answered" => {
            let http = pair("http").and_then(|h| h.parse().ok()).unwrap_or(0);
            let answer =
                hosts::page_answer(&pair("site")?, http, &pair("status").unwrap_or_default());
            Some(match answer {
                hosts::PageAnswer::Gone(reason) => Said::Gone(reason),
                hosts::PageAnswer::Later { reason, seconds } => Said::Later {
                    reason,
                    seconds: Some(hosts::page_retry_after(
                        pair("retryAfter").as_deref(),
                        seconds,
                    )),
                },
                hosts::PageAnswer::Failed(reason) => Said::Failed(reason),
            })
        }
        "/later" => Some(Said::Later {
            reason: reason(),
            seconds: pair("seconds").and_then(|s| s.parse().ok()),
        }),
        "/links" => Some(Said::Links(chromium::Shown {
            links: list("links"),
            text: list("shown"),
            downloads: list("downloads"),
            title: pair("title"),
        })),
        _ => None,
    }
}

/// Hands a page's files to the engine for row `id`: each link with the
/// browser's cookies for it, the page as the referrer and the browser's user
/// agent, so the host serves them as it did the browser. Says so when the
/// engine cannot use them; returns whether it took them.
fn hand_over(
    app: &AppHandle,
    engine: &Engine,
    run: &haul_core::engine::PageRun,
    files: Vec<chromium::File>,
    referer: Option<&str>,
    agent: Option<&str>,
) -> bool {
    let entries: Vec<hosts::Entry> = files
        .into_iter()
        .map(|f| {
            let mut headers = BTreeMap::new();
            let wanted = [
                ("Referer", referer.map(str::to_string)),
                ("Cookie", f.cookie),
                ("User-Agent", agent.map(str::to_string)),
            ];
            for (name, value) in wanted {
                if let Some(value) = value {
                    headers.insert(name.to_string(), value);
                }
            }
            hosts::Entry {
                url: f.url,
                name: f.name.filter(|n| !n.is_empty()),
                size: f.size,
                body: f.body,
                headers,
                ..hosts::Entry::default()
            }
        })
        .collect();
    let count = entries.len();
    match engine.page_files(run, entries) {
        Ok(false) => false,
        Ok(true) => {
            let id = run.id();
            tracing::info!("took over {count} file(s) for item {id}");
            true
        }
        Err(e) => {
            notify(app, "Could not use that download", &e);
            false
        }
    }
}

fn passes(all: &Mutex<HashMap<String, PassSlot>>) -> MutexGuard<'_, HashMap<String, PassSlot>> {
    haul_core::lock::held(all)
}

fn lock(stay: &Mutex<Stay>) -> MutexGuard<'_, Stay> {
    haul_core::lock::held(stay)
}

/// Sends the window back to the host's page: back in its history first,
/// which keeps the page as it was, then to the page itself if that left it
/// away still. Off the handler's thread, since navigating from inside the
/// webview's own event would re-enter it.
fn send_back(window: WebviewWindow, back: SendBack, stay: Arc<Mutex<Stay>>) {
    std::thread::spawn(move || {
        let Ok(page) = back.page.parse::<Url>() else {
            return;
        };
        if back.history {
            let _ = window.eval("history.back()");
            std::thread::sleep(Duration::from_millis(1500));
            let away = window
                .url()
                .is_ok_and(|now| !lock(&stay).is_home(now.as_str()));
            if !away {
                return;
            }
        }
        let _ = window.navigate(page);
    });
}

#[derive(Clone)]
struct Capture {
    app: AppHandle,
    engine: Engine,
    id: String,
    /// The page the window was opened on.
    run: haul_core::engine::PageRun,
    label: String,
    user_agent: Option<String>,
    stay: Arc<Mutex<Stay>>,
}

impl Capture {
    fn on_download(&self, event: DownloadEvent<'_>) -> bool {
        let DownloadEvent::Requested { url, destination } = event else {
            return true;
        };
        let name = destination
            .file_name()
            .map(|n| n.to_string_lossy().into_owned());
        self.take(url, name);
        false
    }

    /// Popups are mostly ads; one that opens a file is the download itself,
    /// and one on the host's own site loads in place, unless the page goes
    /// on by itself first.
    fn on_popup(&self, url: Url) -> NewWindowResponse<Wry> {
        if matches!(url.scheme(), "http" | "https") && hosts::guess_name(url.as_str()).is_some() {
            self.take(url, None);
            return NewWindowResponse::Deny;
        }
        let at = Instant::now();
        let in_place = lock(&self.stay).opened(url.as_str(), at);
        haul_core::debug::emit(
            "page",
            json!({ "event": "popup", "id": self.id, "url": url.as_str(), "in_place": in_place }),
        );
        if in_place {
            let this = self.clone();
            std::thread::spawn(move || {
                std::thread::sleep(stay::GRACE);
                let page = lock(&this.stay).open_now(at).and_then(|p| p.parse().ok());
                if let (Some(page), Some(window)) = (page, this.app.get_webview_window(&this.label))
                {
                    let _ = window.navigate(page);
                }
            });
        }
        NewWindowResponse::Deny
    }

    /// Hands the download to the engine with the page's cookies, then closes
    /// the window.
    fn take(&self, url: Url, name: Option<String>) {
        let file = Handed {
            url: url.to_string(),
            name,
            size: None,
            body: None,
        };
        self.take_files(vec![(url, file)], None, None);
    }

    /// The page shows links to hosts Haul knows, or wrappers: they stand in
    /// for the row, and the window closes. Other links leave it open.
    fn listed(&self, shown: chromium::Shown) {
        let this = self.clone();
        // Adding links starts their lookups, which need the async runtime;
        // this runs on the window's own thread, which has none.
        tauri::async_runtime::spawn(async move {
            let s = shown;
            if this.engine.page_listed(
                &this.run,
                &s.links,
                &s.text,
                &s.downloads,
                s.title.as_deref(),
            ) == 0
            {
                return;
            }
            if let Some(window) = this.app.get_webview_window(&this.label) {
                let _ = window.close();
            }
        });
    }

    /// The page says its file is gone: the mirror failed, and the window
    /// closes without asking anyone.
    fn gone(&self, reason: &str) {
        if tell_engine(
            &self.app,
            &self.engine,
            &self.run,
            PageSaid::Gone(reason.to_string()),
        ) {
            self.close_soon();
        }
    }

    /// The page said something that may not last: the mirror failed for now,
    /// and the window closes without asking anyone.
    fn failed(&self, reason: &str) {
        let said = PageSaid::Failed(reason.to_string());
        if tell_engine(&self.app, &self.engine, &self.run, said) {
            self.close_soon();
        }
    }

    /// The page could not hand out its link this time: it is tried again
    /// later, and the window closes without asking anyone.
    fn later(&self, reason: &str, seconds: Option<u64>) {
        let said = PageSaid::Later {
            reason: reason.to_string(),
            seconds,
        };
        if tell_engine(&self.app, &self.engine, &self.run, said) {
            self.close_soon();
        }
    }

    /// Closes the window, not from inside the webview's own event.
    fn close_soon(&self) {
        if let Some(window) = self.app.get_webview_window(&self.label) {
            std::thread::spawn(move || {
                let _ = window.close();
            });
        }
    }

    /// Hands what the page gave (a file, or a folder's files) to the engine,
    /// each link with the page's cookies for it ([`hand_over`]), then closes
    /// the window. The user agent the page reports stands in when the window
    /// was opened without one. A wrapper's page Haul finds what it holds in
    /// (`shown`, the parts of it Haul reads) unwraps to that instead.
    fn take_files(&self, files: Vec<(Url, Handed)>, agent: Option<String>, shown: Option<String>) {
        let mut this = self.clone();
        if this.user_agent.is_none() {
            this.user_agent = agent;
        }
        // Reading cookies needs the main thread, which is running this handler.
        std::thread::spawn(move || {
            if !this.engine.page_current(&this.run) {
                return;
            }
            let window = this.app.get_webview_window(&this.label);
            let page = window.as_ref().and_then(|w| w.url().ok());
            let cookie = |link: &Url| -> Option<String> {
                let cookies = window.as_ref()?.cookies_for_url(link.clone()).ok()?;
                (!cookies.is_empty()).then(|| {
                    cookies
                        .iter()
                        .map(|c| format!("{}={}", c.name(), c.value()))
                        .collect::<Vec<_>>()
                        .join("; ")
                })
            };
            let files = files
                .into_iter()
                .map(|(link, file)| chromium::File {
                    cookie: cookie(&link),
                    url: link.to_string(),
                    name: file.name,
                    size: file.size,
                    body: file.body,
                })
                .collect();
            let said = PageSaid::Files {
                files,
                shown,
                referer: page.as_ref().map(Url::to_string),
                agent: this.user_agent.clone(),
            };
            if tell_engine(&this.app, &this.engine, &this.run, said)
                && let Some(window) = window
            {
                let _ = window.close();
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn handoff_recognizes_the_download_and_page_level_limits() {
        let script = r#"
          const assert = require('node:assert/strict');
          const vm = require('node:vm');
          const source = require('node:fs').readFileSync('src/handoff.js', 'utf8');
          function run(href, status, text) {
            const window = { __haulDevTools: true };
            window.top = window;
            const document = {
              readyState: 'complete', body: {innerText: text},
              addEventListener(event, callback) { if (event === 'DOMContentLoaded') callback() },
              getElementById(id) {
                if (id === 'download-link') return { getAttribute: () => 'https://vikingfile.com/d/abc/Example.rar' };
                if (id === 'filename') return { textContent: 'Example.rar' };
              },
            };
            class MutationObserver {
              constructor(fn) { this.fn = fn }
              observe() { this.fn() }
            }
            vm.runInNewContext(source, {
              window, document, MutationObserver, URL, URLSearchParams, location: {href},
              navigator: {userAgent: 'test'}, setInterval() {},
              performance: {getEntriesByType: () => [{responseStatus: status}]},
            });
            return window.__haulHandoff;
          }
          const file = run('https://vik1ngf1le.online/f/abc', 200, '').files[0];
          assert.equal(file.name, 'Example.rar');
          assert.equal(file.url, 'https://vikingfile.com/d/abc/Example.rar');
          const folder = 'https://gofile.io/d/abc';
          assert.equal(run(folder, 429, '').answered.http, 429);
          assert.equal(run(folder, 200, 'Too many requests').answered.http, 429);
          assert.match(run(folder, 200, 'Home\nGofile servers are temporarily unreachable').later, /unreachable/);
          assert.equal(run(folder, 200, 'Example.rar'), undefined);

          // A page whose unrelated counter changes every 80 ms must
          // still give up its links in bounded time.
          const window = { __haulDevTools: true, __haulLists: true };
          window.top = window;
          let now = 0, seq = 0, change;
          const jobs = new Map();
          const document = {
            readyState: 'complete', title: 'Example', body: { innerText: '' },
            addEventListener() {},
            querySelectorAll: (selector) => selector === 'a[href]:not([rel~="sponsored" i])' ? [{ href: 'https://files.example/part1.rar' }] : [],
          };
          vm.runInNewContext(source, {
            window, document, URL, URLSearchParams, location:{href:'https://post.example/page'},
            MutationObserver: class { constructor(f){ change=f } observe(){} },
            setInterval(){},
            setTimeout(fn,delay){ jobs.set(++seq,{fn,at:now+delay}); return seq },
            clearTimeout(id){ jobs.delete(id) },
          });
          for (now=0; now<=700; now+=10) {
            if (now%80===0) change();
            for (const [id,job] of jobs) if (job.at<=now) { jobs.delete(id); job.fn() }
          }
          assert.equal(window.__haulHandoff.links[0], 'https://files.example/part1.rar');
          assert.equal(jobs.size,0);
        "#;
        let Ok(out) = std::process::Command::new("node")
            .args(["-e", script])
            .current_dir(env!("CARGO_MANIFEST_DIR"))
            .output()
        else {
            eprintln!("no node here: skipped");
            return;
        };
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    /// `handoff.js`'s `real` gives a stand-in's address in its real form,
    /// as `hosts::real` does, and leaves every other address alone. Run in
    /// Node (CI has it); skipped where there is none.
    #[test]
    fn handoff_names_a_stand_in_by_its_real_address() {
        let start = HANDOFF
            .find("const real = ")
            .expect("handoff.js defines real");
        // The statement's own `;`, whatever line endings the checkout has.
        let end = start + HANDOFF[start..].find(';').expect("one statement");
        let cases = [
            (
                "http://filecrypt.cc.localhost:8799/Container/AAAAAAAA.html",
                "https://filecrypt.cc/Container/AAAAAAAA.html",
            ),
            (
                "http://api.gofile.io.localhost:8799/contents/abc123?wt=x",
                "https://api.gofile.io/contents/abc123?wt=x",
            ),
            ("http://gofile.io.localhost:8799", "https://gofile.io"),
            (
                "http://localhost:8799/files/a.rar",
                "http://localhost:8799/files/a.rar",
            ),
            (
                "http://127.0.0.1:8799/files/a.rar",
                "http://127.0.0.1:8799/files/a.rar",
            ),
            ("https://site.example/a.rar", "https://site.example/a.rar"),
        ];
        let inputs = serde_json::to_string(&cases.map(|(i, _)| i)).unwrap();
        let script = format!(
            "const window = {{ __haulStandIn: true }}; {}; console.log(JSON.stringify({inputs}.map(real)));",
            &HANDOFF[start..end]
        );
        let Ok(out) = std::process::Command::new("node")
            .args(["-e", &script])
            .output()
        else {
            eprintln!("no node here: skipped");
            return;
        };
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let got: Vec<String> = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(got, cases.map(|(_, want)| want));
    }

    #[test]
    fn a_page_hands_off_its_files() {
        let files = r#"[{"url":"https://cdn.example/a b.rar","name":"a b.rar","size":5},{"url":"https://cdn.example/c.rar"},{"url":"javascript:alert(1)"}]"#;
        let mut sent = Url::parse("https://haul.invalid/take").unwrap();
        sent.query_pairs_mut()
            .append_pair("files", files)
            .append_pair("agent", "UA");
        let Some(Said::Files { files, agent, .. }) = said(&sent, None) else {
            panic!("no files");
        };
        let links: Vec<&str> = files.iter().map(|(l, _)| l.as_str()).collect();
        assert_eq!(
            links,
            ["https://cdn.example/a%20b.rar", "https://cdn.example/c.rar"],
            "http(s) only"
        );
        assert_eq!(files[0].1.name.as_deref(), Some("a b.rar"));
        assert_eq!(files[0].1.size, Some(5));
        assert_eq!(agent.as_deref(), Some("UA"));
        // With a window nonce active, forged handoffs without it are refused.
        assert_eq!(said(&sent, Some("abc123")), None);
        sent.query_pairs_mut().append_pair("_n", "abc123");
        assert!(matches!(
            said(&sent, Some("abc123")),
            Some(Said::Files { .. })
        ));
        for other in [
            "https://vik1ngf1le.online/f/x",
            "https://haul.invalid/take?files=%5B%7B%22url%22%3A%22javascript%3Ax%22%7D%5D",
            "https://haul.invalid/take",
        ] {
            assert_eq!(said(&other.parse().unwrap(), None), None, "{other}");
        }
    }

    #[test]
    fn a_page_says_how_long_its_host_limits_the_address() {
        let later = |url: &str| said(&url.parse().unwrap(), None);
        let limit = |seconds| {
            Some(Said::Later {
                reason: "limit".into(),
                seconds,
            })
        };
        assert_eq!(
            later("https://haul.invalid/later?reason=limit&seconds=6939"),
            limit(Some(6939))
        );
        assert_eq!(
            later("https://haul.invalid/later?reason=limit"),
            limit(None)
        );
        assert_eq!(
            later("https://haul.invalid/gone?reason=limit"),
            Some(Said::Gone("limit".into()))
        );
    }

    #[test]
    fn an_unknown_answer_fails_for_now_as_over_devtools() {
        let url = "https://haul.invalid/answered?site=gofile.io&http=200&status=error-other";
        assert!(matches!(
            hosts::page_answer("gofile.io", 200, "error-other"),
            hosts::PageAnswer::Failed(_)
        ));
        assert!(matches!(
            said(&url.parse().unwrap(), None),
            Some(Said::Failed(_))
        ));
    }

    #[test]
    fn a_window_loads_a_folder_again_once_its_held_back_scripts_are_free() {
        let start = Instant::now();
        let at = |s| start + Duration::from_secs(s);
        let read = |stage: &str, limited: u64| json!({"folderStage": stage, "limited": limited});
        let mut scripts = HeldScripts::default();
        assert!(!scripts.due(&read("waiting", 0), at(1), at(30)));
        assert!(!scripts.due(&read("waiting", 1), at(2), at(30)));
        // A read that did not answer says nothing.
        assert!(!scripts.due(&serde_json::Value::Null, at(3), at(30)));
        // Another one refused: the wait starts over.
        assert!(!scripts.due(&read("waiting", 2), at(5), at(30)));
        assert!(!scripts.due(&read("waiting", 2), at(10), at(30)));
        assert!(scripts.due(&read("waiting", 2), at(11), at(30)));
        // Loaded again: what is held back now has its own wait.
        assert!(!scripts.due(&read("waiting", 1), at(12), at(30)));
        // The folder was asked for after all.
        assert!(!scripts.due(&read("requested", 1), at(18), at(30)));
        // No time left to read the folder after it.
        assert!(!scripts.due(&read("waiting", 1), at(20), at(30)));
        assert!(!scripts.due(&read("waiting", 1), at(26), at(30)));
    }

    fn closed() -> Result<chromium::Outcome, String> {
        Ok(chromium::Outcome::Closed(Closed::NoDevTools(
            haul_core::pass_ends::Process::default(),
        )))
    }

    const URL: &str = "https://site.example/abc123";

    #[test]
    fn a_page_the_browser_keeps_closing_fails_without_asking_anyone() {
        let stop = std::sync::atomic::AtomicBool::new(false);
        let mut ran = Vec::new();
        let ended = run_tries(&["Edge", "Chrome"], &stop, "abc123", URL, |browser| {
            ran.push(browser);
            closed()
        });
        assert_eq!(
            ran,
            [0, 0, 0, 0, 1],
            "four tries in Edge, then one in Chrome"
        );
        let Tell::Failed(reason) = tell_of(ended, false) else {
            panic!("the page fails, under nobody's name");
        };
        assert!(
            reason.starts_with("Haul's browser closed the page by itself"),
            "{reason}"
        );
    }

    #[test]
    fn a_page_the_browser_shows_after_closing_is_taken() {
        let stop = std::sync::atomic::AtomicBool::new(false);
        let mut n = 0;
        let ended = run_tries(&["Edge"], &stop, "abc123", URL, |_| {
            n += 1;
            if n < 3 {
                closed()
            } else {
                Ok(chromium::Outcome::Listed)
            }
        });
        assert!(
            matches!(ended, Ended::Page(chromium::Outcome::Listed)),
            "{ended:?}"
        );
        assert_eq!(tell_of(ended, false), Tell::Nothing);
    }

    #[test]
    fn a_pass_stopped_while_it_closed_is_not_tried_again() {
        let stop = std::sync::atomic::AtomicBool::new(true);
        let mut n = 0;
        let ended = run_tries(&["Edge", "Chrome"], &stop, "abc123", URL, |_| {
            n += 1;
            closed()
        });
        assert_eq!(n, 1);
        assert!(matches!(ended, Ended::Stopped), "{ended:?}");
        // Abandoned: nobody is asked; else a person opened it in Haul.
        assert!(matches!(tell_of(Ended::Stopped, true), Tell::Nothing));
        assert_eq!(tell_of(Ended::Stopped, false), Tell::WantsPerson);
    }

    #[test]
    fn a_first_try_that_never_opened_devtools_is_told_as_before() {
        let stop = std::sync::atomic::AtomicBool::new(false);
        let why = "the browser did not open DevTools in time";
        let ended = run_tries(&["Edge", "Chrome"], &stop, "abc123", URL, |_| {
            Err(why.into())
        });
        assert_eq!(tell_of(ended, false), Tell::NotPassed(why.into()));
    }
}
