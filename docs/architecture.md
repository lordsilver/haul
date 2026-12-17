# Architecture

Haul is a multi-host download manager split into five Rust crates and an embedded web UI:

- `crates/haul-core`: queue engine, mirror selection, host/wrapper/paste resolvers, TLS impersonation (`primp`), ad blocking (`adblock-rust`), shortener walker (`walker`), download-button presser (`presser`), CutCaptcha jigsaw solver (`jigsaw`), local SOCKS5 proxy bridge, and archive extraction.
- `crates/challenge-solver`: optional default-on vendored solver for Cloudflare and AWS WAF challenges (`wreq` + BoringSSL + `v8`), gated behind `haul-core`'s `challenge-solver` feature.
- `crates/haul-cdp`: standalone async, multiplexed Chrome DevTools Protocol (CDP) driver with zero Tauri/GTK dependencies (`CdpClient`, `CdpSession`, `BrowserDaemon`, `DaemonPool`, `CookieJar`, pure-CDP `DOM.*` prober, link-listing and shortener-walk runners).
- `crates/haul-web`: loopback HTTP API, server-sent events (`state`, `progress`, `notice`), debug stream (`/api/debug/*`), and the embedded React/TypeScript web UI (`crates/haul-web/ui/dist`).
- `crates/haul-desktop`: Tauri desktop wrapper (main window, system tray, native notifications, clipboard watcher, interactive **Open here** WebView windows, and background browser-pass orchestration via `haul-cdp`).

## How a link moves from HTTP to a browser pass

Before opening any browser, Haul tries progressively heavier layers and stops at the first one that resolves the link:

1. **Plain HTTP (`reqwest`)**: host APIs, link checkers, and direct page fetches.
2. **Browser TLS impersonation (`primp` Chrome 158 handshake)**: when a page returns `cf-mitigated: challenge` on the TLS handshake, Haul retries the lookup with a Chrome 158 TLS fingerprint before touching a browser (`buzzheavier.com`, `fuckingfast.co`, and `fuckingfast.net` resolve here without a browser).
3. **In-process solver (`challenge-solver`)**: attempts non-interactive Cloudflare/AWS WAF challenges in process when applicable.
4. **Background browser pass (`haul-cdp` + bundled Chromium / Edge / Chrome)**: opens the page out of sight in an isolated `BrowserContext` to clear checks, read JS-rendered listings, solve CutCaptcha widgets, or walk multi-hop shorteners.
5. **Interactive **Open here** window (WebView2 / WebKitGTK)**: only when a gate requires a person (such as an image grid puzzle or a stalled challenge).

## Three generations of Haul's browser-pass architecture

Haul's background page-passing stack has gone through three major redesigns as sites shifted from simple JS redirects to Cloudflare Turnstile, pop-under ad overlays, multi-hop shorteners, and high-concurrency releases.

### Generation 1 — In-app WebView only (`v0.1`–early `v0.11`)

The original desktop app used Tauri's embedded WebView (WebView2 on Windows, WebKitGTK on Linux) for both interactive browsing and background passes (`crates/haul-desktop/src/browser.rs`).

- **How it worked:** a pass opened a hidden/off-screen `WebviewWindow` (`browse-<id>`), injected `handoff.js` before page scripts, intercepted downloads via `DownloadEvent`, and brought the window on screen if the check did not finish within its grace period.
- **Why it hit a wall:** Cloudflare Turnstile consistently demanded a manual checkbox click inside embedded WebView2, whereas full Edge/Chrome cleared the same check silently. WebView2 also lacked CDP primitives such as `Page.createIsolatedWorld` (needed so Cloudflare's interstitial cannot detect DOM probes), closed-shadow-root inspection for CutCaptcha, and native network-stack request blocking.
- **What survived:** the interactive **Open here** WebView window (with host/wrapper navigation containment and `handoff.js` recipes) and the Linux fallback when no Chromium binary is configured.

### Generation 2 — Multi-process per-site warm pool + synchronous CDP (`v0.11`–`v0.12.12`, PRs `#66`–`#81`)

To clear Cloudflare Turnstile silently and handle multi-hop shorteners and CutCaptcha, Haul introduced a full-browser CDP driver in `crates/haul-desktop/src/chromium.rs` driven over DevTools (`--remote-debugging-port`).

- **How it evolved:** started as one cold Edge/Chrome launch per pass (`--user-data-dir=<site>`), then added isolated-world walking (`#66`, `#70`), on-device CutCaptcha ticking and jigsaw solving (`#68`, `#69`), a bundled pinned `ungoogled-chromium 159.0.8154.58` build, a persistent per-site warm browser pool (up to 3, later 6 concurrent off-screen processes), native ad/pop-under blocking (`Network.setBlockedURLs` + `adblock-rust` EasyList/EasyPrivacy snapshot), universal fallback download-button pressing (`#78`), and the `primp` Chrome 158 TLS fast-path (`#79`).
- **Structural bottlenecks that drove Generation 3:**
  - **Memory and process bloat:** up to `MAX_WARM_BROWSERS = 6` separate Chromium/Edge OS processes (~180–210 MB RSS each ≈ ~1.2 GB RAM), each holding a full `--user-data-dir=<site>` disk profile.
  - **Fragile profile lifecycle:** required per-profile mutexes, Win32 off-screen taskbar polling (`WarmGuard`), crash-restore preference patching (`mark_closed_cleanly`), and stray-process killers (`end_stray_profile`).
  - **Synchronous CDP + polling:** each pass ran on a dedicated OS thread (`std::thread::spawn`) driving synchronous `tungstenite` with a 200 ms `cdp.pump()` loop, while `handoff.js` ran a competing page-world click/gate poller that could race with CDP clicks and trigger Cloudflare check loops.
  - **Full-snapshot SSE rebuilds:** every 1-second active download or pass-queue tick rebuilt and serialized the entire queue `Snapshot` over `GET /api/events`.

### Generation 3 — Single-daemon async `haul-cdp` + JSON `CookieJar` + compact SSE deltas (`31dd1cd`–`1e7036d`, PR `#91`)

Generation 3 extracts the CDP engine into standalone `crates/haul-cdp` and retires the multi-process warm pool, synchronous WebSocket loop, and competing page-world click loop.

- **Single shared browser daemon (`BrowserDaemon` / `DaemonPool`):** one long-lived Chromium/Edge process per `(EngineKind, exe, headless)` hosts up to 6 concurrent passes (`16` with `HAUL_OBSCURA`) via isolated `Target.createBrowserContext({ proxyServer })` contexts instead of separate OS processes per site. On Windows, a Kernel Job Object (`WinJob` with `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`) terminates the entire browser tree automatically if `Haul.exe` exits or crashes.
- **Per-site JSON `CookieJar`:** replaces multi-megabyte `--user-data-dir=<site>` folders with atomic ~140-byte `<site>.json` files loaded via `Network.setCookies` when a context opens and saved via `Network.getCookies` on `PassContext::finish()`.
- **Async multiplexed CDP (`CdpClient` / `CdpSession`):** one async `tokio-tungstenite` WebSocket per daemon routes responses by JSON-RPC `id` and events by `sessionId` (with `frameId`-scoped routing for browser-level `Browser.downloadWillBegin` events). Per-pass OS threads in `browser.rs` are replaced by Tokio tasks using `tokio::select!`.
- **Deadlock-free reader-task interception:** `Fetch.requestPaused` (navigation guarding + `adblock-rust` subresource filtering) and `Page.javascriptDialogOpening` (auto-dismissing alerts/confirms) are answered directly inside the WebSocket reader task so in-flight `Page.navigate` or `DOM.*` calls cannot deadlock.
- **Zero-JS DOM probing & single click owner:** `checkbox_gate_probe`, `is_interstitial_check`, `has_clearance_cookie`, and `user_agent` (`Browser.getVersion`) run purely over CDP without page-world `document.querySelector` probes, and the competing click/gate loop in `handoff.js` is retired.
- **Windows DevTools reliability & focus hygiene (PR `#91`):** `fetch_version_info` parses `Content-Length` instead of reading to EOF (Chromium's DevTools HTTP server ignores `Connection: close` and keeps keep-alive sockets open), `checkbox_gate_probe` reuses a single `DOM.getDocument` root so `widget_id` is not invalidated before querying the inner checkbox, `drive_loop` delays its first 200 ms interval tick so `Page.frameNavigated` settles `doc_generation`, `Target.createTarget` passes `background: true`, and `taskbar::hide` runs both after `open_pass` and after `Page.navigate` so off-screen `BrowserContext` windows stay hidden from the Windows taskbar.
- **Compact SSE progress deltas (`9f24c56`):** `Engine::progress_tick()` and `LiveTick` emit lightweight `event: progress` deltas (`ItemProgress` / `ProgressTick`) on 1-second active ticks while `applyProgress()` in the UI patches only changed rows and preserves untouched object references for React memoization.

## Side-by-side comparison

| Aspect | Gen 1 (WebView only) | Gen 2 (Multi-process warm pool) | Gen 3 (`haul-cdp` single daemon) |
| --- | --- | --- | --- |
| Background engine | Embedded WebView2 / WebKitGTK | Bundled Chromium / Edge / Chrome (up to 6 OS processes) | Single shared Chromium / Edge / Chrome daemon (optional `HAUL_OBSCURA`) |
| Isolation & state | Shared WebView2 profile | Per-site `--user-data-dir` folder + profile lock | `Target.createBrowserContext({ proxyServer })` + atomic `<site>.json` `CookieJar` |
| Concurrency & I/O | Tauri window callbacks | OS thread per pass + sync `tungstenite` + 200 ms poll | Tokio task per pass + 1 multiplexed async WebSocket + `tokio::select!` |
| `Fetch` / dialogs | WebView navigation hooks | Pumped inline on sync loop | Answered immediately on WS reader task (zero deadlock) |
| Click / gate control | `handoff.js` in page world | `chromium.rs` CDP + competing `handoff.js` loop | Pure CDP in `haul-cdp` / `chromium.rs` (`handoff.js` recipes & link-listing only) |
| Process cleanup | Window close | `WarmGuard`, `mark_closed_cleanly`, `end_stray_profile` | `PassContext::finish()` + Windows `WinJob` (`KILL_ON_JOB_CLOSE`) |
| Approximate RAM (6 passes) | Low (but Turnstile failed) | ~1.0–1.2 GB (6 × ~180–210 MB) | ~1 shared browser process (~3–4× lower on Chromium; ~78 MB measured on Obscura) |
| Live queue updates | Full `state` snapshot | Full `state` snapshot every 1 s | Full `state` on structural changes + compact `progress` deltas every 1 s |

## Tests, benchmarks, and measured numbers

Haul keeps repeatable benchmarks in [`docs/benchmarks/baseline.json`](benchmarks/baseline.json) (compared via `mise run bench:compare`) and engine evaluations in [`experiments/browser/README.md`](../experiments/browser/README.md).

### Pre-migration baseline (`2026-12-13`, Windows 11 x64, 12 logical cores)

From [`docs/benchmarks/baseline.json`](benchmarks/baseline.json):

| Component / suite | Measurement |
| --- | --- |
| Bundled `ungoogled-chromium 159.0.8154.58` (Gen 2 CDP probe) | `964 ms` cold total, `108 ms` warm tab median (`webdriver: false`, isolated world + downloads pass) |
| Microsoft Edge `159.0.4402.55` (Gen 2 CDP probe) | `871 ms` cold total, `101 ms` warm tab median |
| Google Chrome `158.0.8127.109` (Gen 2 CDP probe) | `675 ms` cold total, `92 ms` warm tab median |
| `adblock-rust 0.13.6` (EasyList + EasyPrivacy) | `141,684` rules, `56 ms` parse, `2 ms` FlatBuffers deserialize, `139 µs` avg check, `6/6` accuracy |
| `primp 2.0.2` (Chrome 158 TLS impersonation) | `16` hosts tested, `3` unlocked without a browser (`buzzheavier.com`, `fuckingfast.co`, `fuckingfast.net`) in `233 ms` median |
| `walk_suite` (Edge, median of 3 runs) | `27/27` scenarios passing, `56.7 s` total net walk overhead |

### Alternative browser engine trials (`2026-12-13` & `2026-12-14`)

From [`experiments/browser/README.md`](../experiments/browser/README.md) (uniform Puppeteer CDP probe on Windows):

| Engine | Cold | RSS | Geometry | Fixtures (4) | Fetch guard | Isolated world | Verdict |
| --- | ---: | ---: | --- | --- | --- | --- | --- |
| Edge 159 | `231 ms` | `159 MB` | pass | `4/4` | pass | **pass** | Kept as system fallback beside bundled Chromium |
| Obscura v0.2.9 stealth | `69 ms` | `42 MB` | pass | `4/4` | pass | **fail** (page marker visible) | Optional trial (`HAUL_OBSCURA`) with per-site `FallbackCache` escalation to Chromium |
| Obscura v0.2.9 no-render | `65 ms` | `37 MB` | fail | `4/4` | pass | **fail** | Not suitable for geometry-dependent walks |

Other evaluated engines ruled out in `26d85f4`: **Kitesurf** (Workers-only, unsandboxed local JS), **Camoufox** (BiDi-only, no CDP), **CloakBrowser** (per-launch license key, forbids redistribution, `562 MB`), and **Lightpanda / Samurai** (no Windows binaries).

### Post-migration Gen 3 Windows measurements (`2026-12-15`, `773d41a`, Windows 11 x64, bundled `ungoogled-chromium 159.0.8154.58`)

Measured live against the debug stream and `HAUL_STAND_IN` stand-in server:

| Scenario / metric | Observed result |
| --- | --- |
| Cold shared Chromium daemon launch (`launch_ms` / `setup_ms`) | `385 ms` / `12 ms` (`warm_browsers: 1`) |
| Warm isolated `Target.createBrowserContext` launch (`launch_ms` / `setup_ms`) | `57–60 ms` / `10–12 ms` (reusing the same single `chrome.exe` PID across all passes) |
| Pass teardown (`CookieJar` save + `closeTarget` + `disposeBrowserContext`) | `4–12 ms` |
| Off-screen window & taskbar verification (single & concurrent passes) | Every `chrome.exe` top-level HWND at `(-20000,-20000)`, `WS_EX_TOOLWINDOW=true`, `WS_EX_APPWINDOW=false` |
| `paste2.org` 2-round check clearance | `3.49 s`, persisted `paste2.org.json` (`136 B`) |
| `filecrypt.cc` container check clearance | `1.63 s`, persisted `filecrypt.cc.json` (`138 B`) |
| Multi-hop `short.example` stand-in walk (`captcha` → ad overlay → `AGREE` dialog → countdown → `Get Link` → container) | `14.09 s` (`led_to` container) |
| Concurrent multi-container stand-in release (`releases.example/example-set`) | 1 shared Chromium daemon PID serving concurrent isolated contexts (`115` items / `11` wrappers resolved) |
| `WinJob` process-tree cleanup on forced `Haul.exe` exit | `0` stray `chrome.exe` processes remaining |
| `haul-cdp` test suite (`x86_64-pc-windows-msvc`, live Chromium + mock CDP) | `15/15` tests passed (`7` unit + `8` integration in `1.94 s`, including cookie persistence, inner checkbox click, and puzzle detection) |
| Full `windows-latest` CI suite (PR `#91`, `8f4eb6f`) | All `602` workspace tests + `29/29` `walk_suite` scenarios green |

### Automated test suites covering this stack

- `crates/haul-cdp/tests/cdp_suite.rs` + unit tests in `crates/haul-cdp/src/`: multiplexed CDP sessions, zero-JS `DOM.*` probing, reader-task `Fetch` + dialog handlers, `frameId`-scoped download routing, keep-alive `/json/version` parsing, concurrent `CookieJar` writes, `FallbackCache`, and optional live `HAUL_CHROMIUM` / `HAUL_OBSCURA` passes.
- `crates/haul-cdp/tests/reliability.rs`: event order, deadlines and cleanup against a mock browser, and with `HAUL_CHROMIUM` browser crashes, cancelled launches and context churn (`HAUL_SOAK` sets how many).
- `crates/haul-desktop/src/walk_suite.rs`: 33-scenario real-browser walk, checkbox-gate, and CutCaptcha benchmark run on `windows-latest` CI.
- `crates/haul-core/tests/engine/releases.rs` & `crates/haul-core/tests/suite.rs`: end-to-end release friction and host-resolver model suites.
- `crates/haul-web/ui/src/lib/store.test.ts`: Vitest coverage for `applyProgress()` compact SSE delta patching and object-reference preservation.

## Caveats and open tradeoffs

- **Single-daemon failure blast radius:** because concurrent passes share one `chrome.exe` daemon per `(exe, headless)`, a hard browser-process crash interrupts every in-flight pass on that daemon at once. `BrowserDaemon::client()` detects the dead child/socket and respawns cleanly on the next pass, and Haul retries closed passes automatically.
- **Context-wide cookie persistence:** `CookieJar::capture_from_context()` captures complete isolated-context cookie state via `Storage.getCookies` (falling back to `Network.getAllCookies` and `Network.getCookies` on engines without `Storage.getCookies`), reconciles cookies by site, and persists successful empty captures so expired or revoked sessions are not restored on subsequent passes while preserving on-disk cookies if capture fails.
- **Obscura isolated-world gap:** `haul-cdp` supports `HAUL_OBSCURA` with per-site `FallbackCache` escalation to Chromium, but Obscura v0.2.9 still leaks page markers across `Page.createIsolatedWorld`, so bundled `ungoogled-chromium` (and Edge/Chrome) remain the production pass engine.
- **Multiple HTTP/TLS stacks:** `challenge-solver` brings `wreq` + BoringSSL + `v8` alongside `reqwest` (`rustls`) and `primp` (`primp-rustls`). Keeping `challenge-solver` feature-gated defers TLS-stack consolidation until the solver interface settles (see [Decisions](decisions.md#feature-gating-challenge-solver-instead-of-consolidating-tls-stacks)).
- **Windows-only paths need Windows verification:** Linux CI does not exercise `WinJob`, `taskbar::hide`, `ShellExecuteExW`, or real Windows Chromium DevTools behavior. Keep live Windows checks (`walk_suite` on `windows-latest` CI, `HAUL_CHROMIUM` `cdp_suite` via `cargo xwin`, and `windows-test-build.yml` + `haul-windows-test`) in the loop when changing `haul-cdp` or `haul-desktop`.
