# Browser reliability changes, 17 December 2026

Follows the [16 December report](reliability-2026-12-16.md), starting from 517043f.

## Release notes

* A page opened or closed while the browser's tab list was being read could be lost from that list, or come back to it. A pass whose own page was lost ended as "its page was closed" with the page still there. The list now changes in the order the browser tells of it.
* Cancelling the pass that started the browser no longer stops the launch for the passes waiting on it. Shutdown still stops it.
* The Obscura runners (clearance, listing and walk) end at their deadline or on cancellation even while a command gets no answer. A desktop pass's own commands stop at its deadline, and its last read still runs.
* A listing settles on unchanged links, not on an unchanged number of them. Those runners report a failed navigation at once, with the browser's reason.
* A gofile folder whose scripts the site holds back is loaded again once the site's own wait (`Retry-After`) is over. It used to wait out its 30 seconds and fail for the time being. When gofile refuses the page itself, the pause is the one it asks for instead of two minutes.
* Links to 40 shorteners, link protectors and mirror indexes are taken from a page wherever they stand on it, from the clipboard, and from a paste without their `https://`. They are listed with the wrappers under **Hosts**. Clipboard watching picks them up too.
* Seven more paste sites are read as pastes: pastelink.net, telegra.ph, notes.io, pastebin.pl, pastecode.io, bitbin.it and dpaste.com. filecrypt.co and filecrypt.to count as filecrypt.cc, jpst.it as justpaste.it, graph.org as telegra.ph.
* A file a page hands back is kept when its host was put on hold while the page was open, by another download's limit. It used to be dropped and the page opened again. A page that failed then is the one marked, not the row's next page.
* On Windows without Edge, Chrome or the bundled browser, the pages Haul opens by itself stay out of sight again. They opened on screen, and a gofile folder that gave no answer there held up every other pass.
* Those windows also load a gofile folder again when its scripts are held back, and say how far a folder got when it gives nothing. An answer that may not last fails the link for now, as in the other browsers, instead of waiting 90 seconds.
* The embedded solver's crate and Cargo feature are named `challenge-solver`, not `cf-solver`, as it clears AWS WAF checks too. Its library is `challenge_solver`, its tools `challenge-solve` and `challenge-sites`. Builds that name the old feature need the new name.
* Rust API of `haul-core`: every result of a page goes through its `PageRun` (`finish_page`, `page_files`). `page_gone`, `page_failed`, `page_later`, `page_incomplete`, `page_wants_person`, `page_needs_click`, `page_puzzle`, `page_shows_gate`, `page_not_passed` and `set_files` are gone, and `page_part_conflict` takes the run.
* Rust API of `haul-cdp`: `CdpClient::resources`, `CdpSession::set_deadline` and `probe::navigation_error` are new. Saved data is unchanged.

## Checks

On one Windows PC, debug build, Edge.

| Check | Result |
| --- | --- |
| CDP unit, protocol, fault and private desktop tests | 41 passed |
| Desktop tests, walk suite included | 24 passed |
| Engine tests: unit, whole engine, releases, host suite | 539 passed |
| Embedded solver tests | 30 passed |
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

## Real pages

A test copy with its own data folder opened real links, one site at a time, at Haul's usual pace.

**Gofile (#96).** The same 24 folders, 20 of them with files and 4 deleted, twice before and twice after the change:

| | Before | After |
| --- | --- | --- |
| Folders read correctly | 20 of 24, then 16 of 19 that ended in time | 24 of 24, twice |
| Passes that waited out 30 s | 4, then 2 | 0 |
| Longest pass | 30.2 s | 9.2 s |
| The whole batch | 142 s, then over 200 s | 65 s, then 67 s |
| Reported as wanting a person | 0 | 0 |

The cause: a folder's page asks for some 45 files, and the site answers `429` with a `Retry-After` of about six seconds after some four pages in a row. One missing script keeps the page on its spinner. Which folder stalls depends only on its turn.

**Gofile in the WebView fallback.** A local stand-in for the site, since the fallback needs a PC without Edge or Chrome. Seven folders were opened in real WebView2 windows:

| Folder | Outcome |
| --- | --- |
| Answers at once | Downloaded |
| Script held back once | Loaded again after 7 s, downloaded |
| Script always held back | Loaded again three times, then waits, naming the script limit |
| Never asks for its files | Waits, saying no request was seen |
| Only subfolders | Waits, saying so |
| Unknown error, deleted | Failed for now; gone |

Before the change the second folder never ended and the five after it never opened. No window showed on screen afterwards.

**Shorteners (#95).** Not settled. One link of family A and two each of B and C were opened. Each family showed a captcha before its first step or right after it, and this run answered none, so each walk was ended there. No walk reached the blog pages where #95 stops.

## A theory ruled out

A walk waits three seconds between presses on one page, so a slower next page looked open to a second press that would cancel it, or to the limit on presses off the walk's site. Scenarios walk-032 and walk-033 hold the next page back five seconds and passed before any change: Edge answers no DevTools command while it waits for the page. They stay in the suite, as the walk relies on this. It does not explain the shortener that still stops early in issue #95.

## Remaining work

* Issue #95 needs whole walks of real links, captcha included. The walk's end now names its reason and counts.
* The provider response matrix, the engine conformance report (#87) and the comparison with and without the embedded solver (#90) are not done.
* The WebView fallback was checked on Windows against a stand-in, not on Linux or against the real site. It cannot read the site's `Retry-After`, so it waits six seconds.
* The soak covers contexts, not hours of mixed passes, a large queue or a crash of Haul itself.
* CPU and memory (#94) are not measured here.
