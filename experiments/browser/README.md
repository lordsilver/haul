# Browser engine experiments (Obscura vs Edge/Chrome)

Windows, 13 December 2026. **Not part of the Haul build.** Nothing in this folder is compiled into Haul or shipped in a release; it is kept so the trials can be rerun and the numbers checked.

**Recommendation.** Keep Edge and Chrome for routine use. Obscura deserves a trial on simple listings: it returned the right results much faster on short local pages, but its page isolation and navigation behaviour differ from Chromium's (see *Compatibility findings*). These tests say nothing about live CAPTCHA performance.

## What is here

| File | What it is |
| --- | --- |
| `haul.patch` | Test-only Obscura adapter for `haul-desktop` (`chromium.rs`, `walk_suite.rs`). Every change is behind `cfg!(test)` and an `obscura.exe` path check, so it cannot affect a release build — but it does alter the walk suite, so do not commit it to the main tree. |
| `test-obs.cjs` | Node harness: Obscura (rendering / no rendering) against Haul's own button-extraction script and fixtures, cold and warm timings. |
| `obs-cdp.cjs`, `obs-abort.cjs` | The same harness checking how an unwanted navigation is refused: empty 204 response (`obs-cdp`) vs cancelling the request (`obs-abort`), plus execution-context isolation. |
| `drivers2.cjs` | Driver comparison: Playwright/Puppeteer with Edge, Chrome and Firefox. |
| `package.json`, `package-lock.json` | `playwright-core` and `puppeteer-core` for the Node harnesses. |
| `logs/` | Raw output of every run quoted below (absolute local paths trimmed). |

## Rerunning

Prerequisites: Edge and/or Chrome installed in the default location, Node 22+, and the Windows builds of [Obscura v0.2.9](https://github.com/h4ckf0r0day/obscura/releases/tag/v0.2.9) (check the published SHA-256). The Node scripts expect `obscura.exe` in a subfolder next to them named after the build (e.g. `obs/obscura.exe`, `obs-no-render/obscura.exe`) and read Haul's fixtures from `crates/haul-desktop/src/`, so run them from the repository root:

```sh
cd experiments/browser && npm ci && cd ../..
node experiments/browser/test-obs.cjs
node experiments/browser/drivers2.cjs
```

For the Rust walk suite with Obscura (the ten-case table):

```sh
git apply experiments/browser/haul.patch
# point Haul's browser setting / test at obscura.exe, then:
cargo test -p haul-desktop every_scenario_is_walked_to_where_it_leads -- --nocapture
git apply -R experiments/browser/haul.patch
```

Set `HAUL_TRIAL_OBS=1` to enable the adapter's attachment-recognition and request-cancel paths.

## The same ten local cases in Haul

Haul's Rust driver on the same ten local test pages. Loopback addresses were used because Obscura failed to resolve the suite's wildcard `*.localhost` names. Up to four passes ran concurrently. Times include a calibration pass and cleanup; each row is one complete run.

| Engine and log | Exact results | Test time | Simple link | Ad layer and popunder | Three staged mirrors | File after 3 s timer |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| [Edge 159](logs/edge-ten.log) | 10/10 | 6.55 s | 0.6 s | 1.2 s | 2.1 s | 3.7 s |
| [Chrome 158](logs/chrome-ten.log) | 10/10 | 6.17 s | 0.5 s | 1.0 s | 1.9 s | 3.8 s |
| [Obscura 0.2.9](logs/obsfinal.log) | 10/10 | 4.06 s | 0.1 s | 0.4 s | 1.3 s | 3.5 s |
| [Obscura, no rendering](logs/obsfinalnr.log) | 10/10 | 4.08 s | 0.1 s | 0.4 s | 1.3 s | 3.5 s |

The ten cases were picked for local compatibility. They exclude live challenges, credentials, proxy continuity, archive payload verification and the other 13 scenarios. The adapter kills the Obscura server directly; graceful shutdown and profile persistence still need work. The timing advantage is largest when the page itself does little waiting.

### Compatibility findings

- Obscura starts without a page target; the adapter creates one before attaching.
- Haul's usual empty (204) response to an unwanted navigation leaves the page intact in Chrome, but both Obscura builds lost the page. Cancelling the request kept the intended button in all three. See [empty-response](logs/obs-cdp.log) and [cancellation](logs/obs-abort.log) results.
- Both Obscura builds initially missed a file handoff, even with a 16 s budget. The response was a main-frame attachment; the adapter recognises that response and both builds then pass. That check is specific to the local file test.
- **Isolation gap:** Obscura's separate execution context could read a marker set by the page; Chrome's could not. Haul relies on keeping page scripts away from its own observations, which is the main blocker to integrating Obscura.

## Driver and browser reuse

Same simple link and Haul's button-extraction script, outside the queue. Median of five. *Cold* = launch, new context, load, check, close. *Warm* = running process, fresh context created and closed. Excludes Haul's browser protections and download handling.

| Driver | Cold | Warm |
| --- | ---: | ---: |
| Puppeteer + Obscura | 63 ms | 14 ms |
| Puppeteer + Obscura, no rendering | 65 ms | 13 ms |
| Playwright + Chrome | 299 ms | 85 ms |
| Puppeteer + Chrome | 329 ms | 67 ms |
| Playwright + Edge | 457 ms | 93 ms |
| Playwright + Firefox | 1,039 ms | 149 ms |

Puppeteer's direct Edge launch exited before attaching; Playwright's Edge run worked. Reuse looks useful for a long queue, but this prototype uses clean contexts and does not exercise per-site cookies, route changes or crash recovery. Timings: [driver2.log](logs/driver2.log), [obs.log](logs/obs.log).

## Not tested

Lightpanda and Samurai were not run: no native Windows binaries in the releases checked, and WSL/Docker were unavailable. A separate catalog study (different sites and workload) had one Obscura configuration find 18/18 entries versus 16 for two Lightpanda paths.

## What did ship from this work

Haul now retries its first local DevTools connection sooner. Six runs of the simple-link case (each with its own calibration launch) went from a rounded median of 0.6 s to 0.5 s ([bench-cold](logs/bench-cold-0.log), [bench-quick](logs/bench-quick-0.log)). Edge ([log](logs/quickedge.log)) and Chrome ([log](logs/quickchrome.log)) passed all 23 regular scenarios. No browser engine or driver was added to the release.
