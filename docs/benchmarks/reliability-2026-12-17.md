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
* A page that makes more requests at once than a pass can follow no longer ends it. Such a pass was given up in under a second as "browser event history incomplete"; it now goes on with what the page shows. An empty folder is still not believed after such a gap, and a pass that lost track of the page itself still ends.
* On a site Haul has no code for, every request is judged by one table ([What an answer means](../protections.md#what-an-answer-means)). A missing file is always tried again later: behind a browser check it used to count as deleted. A server that answers `HEAD` with a 404 but has the file gives it. A page that turns busy (503) or goes missing between two requests is waited for or failed for now instead of being opened in a browser.
* The embedded solver's crate and Cargo feature are named `challenge-solver`, not `cf-solver`, as it clears AWS WAF checks too. Its library is `challenge_solver`, its tools `challenge-solve` and `challenge-sites`. Builds that name the old feature need the new name.
* Walks through shorteners get past more of what their pages do: several presses on one article page, a "Continue" that only scrolls, buttons whose first clicks open adverts, a fake button above the real one, and a next page that opens in a new tab while this one goes to an advert. Countdowns that stopped when another page had the focus now run on.
* Countdowns that only an article page counts run ten times as fast. The shortener's own waits are left alone. A hurried walk that comes to nothing is walked again at the page's own pace.
* A container whose page passed but whose link was then refused was opened again at once, without end: some fifty times a minute, until its site shut the address out. The browser now fetches the container's link file itself, so Haul seldom has to ask for it. A page whose links come to nothing three times in a row waits for the row's timer (5, 20, then 60 minutes).
* Containers are asked for at the pace Haul asks any site about files: four at once, then one a second, slower after a "too many requests". A page with 15 containers used to ask for all of them within a second, and the site then refused the address.
* A container's names are used only when they are file names. A check's title ("Just a moment...") or a notice ("Down for Maintenance") no longer names a download, and two parts of an archive with the same notice no longer become one row. Words after a file's name are cut off, so the file joins its copies on other hosts.
* A container of one file on many hosts is one row, with the hosts whose links have no name in it.
* A host's page whose title or heading says the file is gone, or its `/error?e=…` page saying so, marks the link dead. It used to wait for a person, or stay "Not started".
* A row no longer names its release twice, and one waiting for Haul's browser says so instead of "a gate Haul cannot answer".
* Haul looks over the whole list whenever it saves it and logs what cannot be right. The tests hold every list to the same rules.
* A pass whose CutCaptcha jigsaw refused its third answer, or whose sixth picture is not sure either, ends then instead of waiting out its extra 75 seconds. It says "CutCaptcha jigsaw not solved", not that the checkbox was pressed and the page did not advance. It is tried again as before.
* A wrapper that failed because its host was off is read once the host is switched back on, as downloads are. Wrappers have no switch on the Hosts page, so this is for `disabled_hosts` and the API.
* Rust API of `haul-core`: every result of a page goes through its `PageRun` (`finish_page`, `page_files`). `page_gone`, `page_failed`, `page_later`, `page_incomplete`, `page_wants_person`, `page_needs_click`, `page_puzzle`, `page_shows_gate`, `page_not_passed` and `set_files` are gone, and `page_part_conflict` takes the run.
* Rust API of `haul-core`: `Entry` has a `body`, and `Engine::audit` is new.
* Rust API of `haul-cdp`: `CdpClient::resources`, `CdpSession::set_deadline`, `CdpSession::dropped_page_events` and `probe::navigation_error` are new. Saved data is unchanged.

## Checks

On one Windows PC, debug build, Edge.

| Check | Result |
| --- | --- |
| CDP unit, protocol, fault and private desktop tests | 42 passed |
| Desktop tests, walk suite included | 24 passed |
| Engine tests: unit, whole engine, releases, host suite | 554 passed |
| Embedded solver tests | 30 passed |
| HTTP API tests | 22 passed |
| Screen tests, types and style | 31 passed, clean |
| Walk suite off-screen | 41 of 41 |
| Browser crash with two passes open, three times in a row | Passes end, the next one opens |
| 1,000 contexts finished, dropped or cancelled in Edge (`HAUL_SOAK=1000`) | No context, page, session or command left |
| Synthetic recipe and report tests | 13 passed |
| Formatting, and Clippy with warnings denied | Passed |

The tab list test failed before its fix. Scenario walk-034, a page that makes 4,000 requests before its button, ended after 0.4 s before its fix and gets through in 2.4 s after it, of which the page takes 2 s. The launch test fails again with the launch given back to the caller.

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

**Shorteners (#95).** Links on four shortener sites of three families. Before, 4 of 20 walks reached their link, in up to 59 s. After, 12 of the 13 links walked got there on the first walk, in 33 to 46 s; one walk ended early, cause unknown. Eight more links were not reached before the run was stopped.

The nine links left were walked the same afternoon with 40814a9: the eight, and the one that had ended early (a press had landed on a paste site's home page). All nine got there on the first walk, in 33 to 54 s. They are on two of the four sites; the other two were last walked in the morning.

**A container behind CutCaptcha (#102).** One container, filecrypt.cc, 40814a9. No limit this time.

| Pass | Outcome |
| --- | --- |
| First | 106 s. Three jigsaw answers, at least two refused; then nothing for 59 s |
| Second, by itself about 90 s later | 32 s. Second answer taken, 13 files listed |

The first showed the long wait and the wrong reason, both now fixed and covered by scenario walk-048. The stall #102 is about, a tick taken and the page not moving on, did not happen.

## A theory ruled out

A walk waits three seconds between presses on one page, so a slower next page looked open to a second press that would cancel it, or to the limit on presses off the walk's site. Scenarios walk-032 and walk-033 hold the next page back five seconds and passed before any change: Edge answers no DevTools command while it waits for the page. They stay in the suite, as the walk relies on this. It does not explain the shortener that still stops early in issue #95.

## Remaining work

* The pace containers are asked at, and the wait after three refused links, were checked in tests only: the site was refusing the address by then.
* Links with no file name (#99), a site that refuses the address (#100), dead files behind a browser check (#101), a CutCaptcha pass that stalled once after its tick (#102, not seen again), and more checks on the list as a whole (#103).
* The follow-up below covers engine conformance and local builds with and without the embedded solver. Live challenge parity remains unmeasured.
* The WebView fallback was checked on Windows against a stand-in, not on Linux or against the real site. It cannot read the site's `Retry-After`, so it waits six seconds.
* The soak covers contexts, not hours of mixed passes, a large queue or a crash of Haul itself.
* CPU and memory (#94) are not measured here.


## Browser and solver follow-up

On 17 December 2026 the Windows probe ran once per engine against the same local server. Chromium was the bundled 159.0.8154.58 build, headless. Obscura was the Windows x64 stealth release 0.2.9 with its published checksum verified. Times include connecting the driver. Memory is the parent process working set, excluding children.

| Engine | Cold start | Working set | Layout, timer, frame, four fixtures and navigation | Page marker visible in isolated world |
| --- | ---: | ---: | --- | --- |
| Chromium | 242 ms | 135 MiB | 8/8 | No |
| Obscura stealth | 60 ms | 44 MiB | 8/8 | Yes |

To repeat, install the locked dependencies in `experiments/browser`, set `HAUL_CHROMIUM` and `HAUL_OBSCURA` to the two executables and `HAUL_PROBE_RESULTS` to a scratch file. Run `node experiments/browser/probe-engines.cjs chromium,obs-stealth` at the repository root.

The execution context leak in #87 persists upstream. Track changes by rerunning the probe when a new release is available. The comparison gives no basis for retiring the embedded solver (#90). The core library suite passed with default features and with `--no-default-features`. A build without the solver has no in-process challenge attempt. Obscura runs in the desktop app and cannot replace that path for the standalone server. Keep the optional solver. These checks do not establish live Turnstile, interstitial or AWS WAF success rates.

## Pass cost and list diagnostics

With live debugging on, Chromium pass end events include `cpu.renderer_ms` and `cpu.gpu_ms` when process counters are available. Each sample covers the shared browser during that pass. Overlapping intervals double count work, and processes exiting before the final sample can be missed. During a live retry a proof request that ended in HTTP 429 coincided with about 105 CPU seconds of renderer work. CPU time sums work across cores. No overall speedup was measured.

Walks now check every 500 ms after five turns without a step, compared with 200 ms during active steps. Browser events can wake them sooner. The release suite shuffles faulty labels, omitted parts and unnamed mirrors, checks the resulting archive and bounds container reads. Saved reports include `list_findings`. Keep these diagnostics in reports so transient list inconsistencies do not prompt the user to intervene.
