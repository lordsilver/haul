# Browser reliability changes, 17 December 2026

Follows the [16 December report](reliability-2026-12-16.md), starting from 517043f.

## Release notes

* A page opened or closed while the browser's tab list was being read could be lost from that list, or come back to it. A pass whose own page was lost ended as "its page was closed" with the page still there. The list now changes in the order the browser tells of it.
* Cancelling the pass that started the browser no longer stops the launch for the passes waiting on it. Shutdown still stops it.
* The Obscura runners (clearance, listing and walk) end at their deadline or on cancellation even while a command gets no answer. A desktop pass's own commands stop at its deadline, and its last read still runs.
* A listing settles on unchanged links, not on an unchanged number of them. Those runners report a failed navigation at once, with the browser's reason.
* Rust API of `haul-cdp`: `CdpClient::resources`, `CdpSession::set_deadline` and `probe::navigation_error` are new. Saved data is unchanged.

## Checks

On one Windows PC, debug build, Edge.

| Check | Result |
| --- | --- |
| CDP unit, protocol, fault and private desktop tests | 41 passed |
| Desktop tests, walk suite included | 21 passed |
| Walk suite off-screen, then headless | 33 of 33, twice |
| Browser crash with two passes open, three times in a row | Passes end, the next one opens |
| 1,000 contexts finished, dropped or cancelled in Edge (`HAUL_SOAK=1000`) | No context, page, session or command left |
| Synthetic recipe and report tests | 13 passed |
| Formatting, and Clippy with warnings denied | Passed |

The tab list test failed before its fix. The launch test fails again with the launch given back to the caller.

```powershell
$env:HAUL_CHROMIUM = "<path to msedge.exe>"
$env:HAUL_SOAK = "1000"
cargo test -p haul-cdp --test reliability
```

## A theory ruled out

A walk waits three seconds between presses on one page, so a slower next page looked open to a second press that would cancel it, or to the limit on presses off the walk's site. Scenarios walk-032 and walk-033 hold the next page back five seconds and passed before any change: Edge answers no DevTools command while it waits for the page. They stay in the suite, as the walk relies on this. It does not explain the shortener that still stops early in issue #95.

## Remaining work

* Issue #95, families B and C, and issue #96 need runs against real pages. The walk's end now names its reason and counts.
* The provider response matrix, the engine conformance report (#87) and the comparison with and without the embedded solver (#90) are not done.
* The WebView fallback has no detailed final read.
* The soak covers contexts, not hours of mixed passes, a large queue or a crash of Haul itself.
* CPU and memory (#94) are not measured here.
