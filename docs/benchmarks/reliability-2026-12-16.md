# Browser reliability changes, 16 December 2026

This working tree starts from 9ff3ccf1455cdb5c16d529a074a05fc853749b54. The Windows debug run used Rust 1.100.1, Node 26.13.1 and Edge 159.0.4402.55. The [walk report](windows-walk-2026-12-16.json) records the executable digest, timings and [31 synthetic scenarios](../../scripts/bench/walk-manifest.json). The suite uses deterministic fixtures without a random seed. The historical baseline remains unchanged.

## Release notes

* Folder timeouts now carry a reason when the Chromium recipe observed a request, rejection, response, invalid payload, empty folder or subfolders only. A timeout alone does not establish a puzzle. A server limit can carry Retry-After.
* A failed button lookup leaves the press budget and navigation clock untouched. Input in flight can account for an immediate navigation. Rejected proposals are paced and expire on idle.
* A pending CDP call cleans up on cancellation. Context creation retains a cleanup owner while awaiting the reply. A partial cookie snapshot cannot erase a complete one. Blocking work keeps its solver slot after cancellation.
* A browser installed at another path uses a separate profile. The profile folder name changes on first use. Old profile directories are left in place. The cookie store remains separate.
* Saved lookup state can now include an incomplete fate. Older builds may reject that value. Keep a pre-update copy of the data directory for rollback. The short active retry marker is in memory only.
* Walk reports require stable scenario IDs. Filtered and unavailable runs are partial. Old walk reports without IDs can still serve as historical reference data but cannot be submitted as full candidate runs.

## Checks

| Check | Result |
| --- | --- |
| Core unit tests without default features | 302 passed, 2 ignored |
| Engine integration without default features | 206 passed, then 1 additional paused lookup test passed separately |
| CDP unit and integration suites | 30 passed |
| Desktop tests with default features | 20 passed including the 31-scenario Edge suite |
| Synthetic recipe and benchmark tests | 13 passed |
| Worker cancellation with 32 callers | Passed with the solver feature on and off |
| Edge comparison against the historical reference | 31 of 31 passed in 28 seconds of batch time, 52.7 seconds of aggregate overhead |

These checks used local test data. The historical comparison spans different fixture counts. It cannot establish a CPU improvement, explain a live site failure or decide which engine to ship.

## Reproduction on Windows

Run from the repository root with a Rust desktop build environment and a discoverable Edge or Chrome installation.

~~~powershell
cargo test -p haul-core --no-default-features --lib --test engine
cargo test -p haul-core --lib cancelled_callers
cargo test -p haul-cdp
$env:HAUL_WALK_JSON = "$PWD/target/walk.json"
cargo test -p haul-desktop
node --test scripts/bench/reliability.test.mjs
node scripts/bench/compare.mjs docs/benchmarks/baseline.json target/walk.json
~~~

For matched measurements, run node scripts/bench/paired.mjs pairs.json. The input is an array of paired blocks. The last test in scripts/bench/reliability.test.mjs supplies a complete synthetic example. Each block shares a seed, manifest, platform, browser digest, profile and concurrency between builds. Use a distinct profile for each warm or cold condition. Use unique block numbers within each group. Each outcome map must include every attempted fixture on both sides. Count timeouts explicitly.

The tool reports candidate minus control medians and percentile intervals from 2,000 resamples of whole blocks with seed 42. A single block has no interval. Review lost and gained fixtures before interpreting cost. A batch with zero successes has no cost per success.

## Remaining work

Pass ownership checks currently live in the desktop registry and the incomplete-page engine transition. Full operation generations across all result commits, streaming callbacks and cookie writes remain open. The browser queue counts overflow but cannot recover a dropped terminal message. WebView has a neutral Gofile timeout but lacks the detailed Chromium final read. In-flight input correlation uses navigation timing and still needs exact document and action identity.

Outstanding evidence includes the live A/B/C outcomes, provider response matrix, controlled M0–M5 paired CPU measurements, Obscura conformance, packaged Windows and Linux comparisons, crash and long-run resource accounting, and end-to-end UI reconnection checks. Browser selection, resource settings, concurrency and embedded solver availability remain unchanged.
