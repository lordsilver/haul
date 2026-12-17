# Host protections

Which shield stands in front of each host Haul targets, what it shows at the
page, what a free download still costs, and the traps that come with each site:
redirects, shared pages, ambiguous answers. The *how Haul gets the file* side
of each host is in [Hosts](hosts.md); this is the protection side.

Measured 2026-12-14 by probing every target domain — hosts, pastes and
generic-route sites alike (apex and file-path shapes) with a Chrome user agent
and scanning headers and bodies for shield markers, plus what the resolvers in
`crates/haul-core/src/hosts/` and the `KNOWN` registry say. Shields change;
treat the table as of that date. Marks-based recognition for the other edge
vendors (DataDome, Akamai, Imperva, HUMAN — in `gates.rs`) was added later and
is unmeasured live: it rests on the vendors' documented shapes, and no target
presents any of them today.

## What the whole target set presents

- **Cloudflare is the only third-party edge shield.** No target shows any
  other edge product except Rootz's DDoS-Guard.
- **The other vendors are recognised, not presented.** No target shows
  DataDome, Akamai, Imperva or HUMAN today, but `gates.rs` now names each by
  its marks (DataDome's challenge host and probe cookie, Akamai's bot-manager
  cookies, Imperva's session cookies and probe script, HUMAN's cookies) and a
  check page's header or deny line can name its shield. Recognition only: no
  solver is attempted against any of them — the seam answers Cloudflare (and
  AWS, below) checks, and a browser gets past these, if at all, on its own.
- **No AWS WAF anywhere.** Two probe rounds over ~33 hostnames found no
  `x-amzn-waf-action`, `gokuProps`, `AwsWafIntegration` or `aws-waf-token`.
  Should one appear, its shapes route to the solver/browser like Cloudflare's
  — the same seam, not a new one.
- **No standalone hCaptcha interstitial.** hCaptcha appears in exactly one
  place: Nitroflare's free download flow, which answers "a reCAPTCHA **or**
  hCaptcha" (see `nitroflare.rs`). The gate recogniser (`gates.rs`) already
  names `Hcaptcha` among the products it can identify, so an hCaptcha that
  ever shows on a page is recognised even though no target presents one today.
- **Turnstile interstitials:** DDownload challenges (homepage and file paths,
  passed out of sight); Vikingfile's link page carries a Turnstile only a
  browser on the host's page can pass; Datanodes embeds the Turnstile script
  on its homepage without challenging.
- **Challenged beyond the hosts:** among the sites Haul mentions but does not
  resolve, ZPaste (`zpaste.net`) and Fuckingfast (`fuckingfast.net`) answer a
  403 "Just a moment..." at the apex — Cloudflare's check on a paste site and
  on a generic-route file host respectively.

## The table

| Site (domains) | Edge shield | Page-level interstitial | Free-download gate | Traps, redirects & wrappers | In Haul |
| --- | --- | --- | --- | --- | --- |
| Google Drive (`drive.google.com`) | none | none | Google's own quota/consent only | Only `/file/<id>` viewer URLs are files; folders and document editors go through normal page handling | yes |
| MediaFire (`mediafire.com`) | Cloudflare | some files' pages behind CF's check; recaptcha markers on pages | page's download button | CF clearance does **not** let Haul's own requests through: the browser that passed takes the address off the page's download button | yes |
| Gofile (`gofile.io`) | Cloudflare | none | via its page; names come late | gofile's site signs API requests with a token from a rotating secret — a request signed with a retired token gets the address banned, so Haul does not sign itself; premium-only API; "Too many requests" makes it wait | yes |
| Buzzheavier (`buzzheavier.com`) | Cloudflare | CF scores each request to the site | htmx endpoint | `/download` answers an htmx request with `hx-redirect` (or `Location`); plain rustls challenged → Chrome-TLS impersonation retry; 429 waited out; no address = file gone or wants a browser; **apex serves Gofile's landing page byte-identical** (same operator) | yes |
| 1fichier (`1fichier.com`) | own stack | none | cooldown + captcha per file; API key lifts both | link checker (`/check_links.pl`) batches ≤30; affiliate parameter dropped; "NOT FOUND" fails the row and closes its window | yes |
| Rapidgator (`rapidgator.net`) | plain nginx (`PHPSESSID`, `__token` cookies) | none | wait, then a reCAPTCHA, per file | off by default (last resort without an account); session token reused and renewed after an error | yes |
| Nitroflare (`nitroflare.com`) | Cloudflare (edge; no interstitial seen) | none at the page today | wait, then a reCAPTCHA **or** hCaptcha, per file | last resort without an account; API v2 premium key | yes |
| MEGA (`mega.nz`, `mega.co.nz`, `transfer.it`) | own stack — `mega.nz` answers 200 with **no `server` header at all** and a `geoip` cookie | none | free transfer allowance; 509 when used up | `mega.co.nz` 308s to `mega.nz`; file/folder keys decrypt names and bytes; transfer.it lists like a folder with `x=` handle and clear node keys | yes |
| DDownload (`ddownload.com`, `ddl.to`) | Cloudflare | **Turnstile challenge**, homepage and file paths | everyone waits 60 s first (`page_takes` 75 s); free: 1 file per ~2 h at ~30 KB/s | the wait is universal, not per-account; `ddl.to` is an alias that 301s to `ddownload.com` | yes |
| Vikingfile (`vikingfile.com`, `vik1ngf1le.online`) | Cloudflare | link page's Turnstile, passable only from the host's page | page pass generates the link | `check-file` lookups one at a time, spaced; 429 waits as asked; link generation may take 45 s → page closed and passed again 90 s later; Edge-hidden pass gets 60 s; tick-box for VPNs/mobile networks; `vik1ngf1le.online` 301s to `vikingfile.com` and is kept as an alias; the old `vik1ngfile.site` no longer resolves and was dropped from the registry | yes |
| FileDitch umbrella (`fileditchfiles.st` direct, `fileguard.cc` wrapper, `filecrypt.cc` wrapper) | nginx, no third-party shield | none at apex | fileditch: direct; fileguard: proof of work (Haul answers, once per vault, one at a time); filecrypt: checkbox (Haul answers) | **all three serve one identical "FileDitch" landing page at apex** — same brand, distinct resolvers on paths; filecrypt falls back to CutCaptcha's widget (Edge out of sight), decrypts `Click'n'Load` links or `.dlc`, and "Not Found" means deleted-or-refused alike; fileguard's PoW is per vault | yes (fileguard/filecrypt are wrappers) |
| Mirrored.to (`mirrored.to`) | — | none | none | wrapper: page links the hosts' table (`mirstats.php`), each host's row a page showing that host's link; file becomes one row of mirrors | yes (wrapper) |
| Rootz (`rootz.so`) | **DDoS-Guard** (`server: ddos-guard`, `__ddg1_`/`__ddg2_`/`__ddgid_` cookies) | none seen — plain GETs pass 200 | 1 download per address every 2 minutes → 429 + `Retry-After` | page carries a `pageToken` its script sends to `/api/files/download-by-short`, which gives id/size/deleted; download via `/api/files/proxy-download/<id>`; password-protected files need a person; the only non-CF shield in the set — a watch item (if it ever overloads, expect a `503` + "Checking your browser before accessing..." interstitial per DDoS-Guard's known shape, not a CF one) | yes |
| Pixeldrain (`pixeldrain.com`) | own stack | none | 5 downloads at once, 6 GB/day per address, then 1 MiB/s | it tells its own allowance (`/api/misc/rate_limits`) | yes |
| The "Easy way to share your files" family: Clicknupload (`clicknupload.org`, `.com`), Daily Uploads (`dailyuploads.net`, `.com`), FreeDlink (`freedl.ink`), FileQ (`fileq.net`), FileKeeper (`filekeeper.net`) | Cloudflare | **Daily Uploads `.com` is challenged** (403 "Just a moment...") while `.net` passes with a `captcha` marker on the page; the rest pass | unverified — no live file links probed | one template/operator across all five taglines; per-domain protection differs (`.com` vs `.net`); `clicknupload.org` HEAD → 302 `?op=login`; `freedl.ink` sets a `splashscreen` cookie; dead/other domains: `fileq.top`/`fileq.su`/`filekeeper.in`/`filekeeper.to` do not resolve, `fileq.io` is CF-fronted but its origin times out (522, likely legacy), `filekeeper.com` does not answer, `fileq.cc` is an unrelated school-district app | **not yet — targets** |
| MegaUp (`megaup.net`) | plain nginx | none | unverified | sets a 24-hour `filehosting` cookie; no markers of any shield | **not yet — target** |
| Datanodes (`datanodes.to`) | Cloudflare | Turnstile **script embedded** on the homepage, but no challenge (200) | unverified | no `<title>` at all; Next.js-style payload (takedown-notice text in JSON); `datanodes.io` does not resolve | **not yet — target** |

## Beyond the hosts: pastes and generic-route sites

Haul also recognises paste sites (the fixed `PASTES` list in `generic.rs`) and
walks other sites through the generic route. Probed 2026-12-14:

| Site | Edge shield | Page-level interstitial | Notes |
| --- | --- | --- | --- |
| ZPaste (`zpaste.net`) | Cloudflare | **challenged — 403 "Just a moment..."** | the only challenged paste in the set; a paste behind CF's check is passed out of sight and its Turnstile pressed ("Verify & continue") before its list is read |
| Paste2 (`paste2.org`) | Cloudflare | none — passes | |
| Pastebin (`pastebin.com`) | Cloudflare | none — passes | |
| Rentry (`rentry.co`) | Cloudflare | none — passes | |
| JustPaste (`justpaste.it`) | nginx | none — passes | |
| ControlC (`controlc.com`) | Cloudflare | Turnstile **script embedded**, no challenge (200) | |
| Pastes.io (`pastes.io`) | Cloudflare | none — passes | |
| Paste.ee (`paste.ee`) | Caddy | — | **301s to `pastee.dev`**; `paste.ee` is now an alias of `pastee.dev`, which is what the paste list holds, so pastes are recognised at either domain |
| Pastelink (`pastelink.net`), Telegraph (`telegra.ph`, `graph.org`), Notes.io (`notes.io`), Pastebin.pl (`pastebin.pl`), PasteCode (`pastecode.io`), BitBin (`bitbin.it`), dpaste (`dpaste.com`) | not recorded | none — passes | added 2026-12-17, once a public paste of each showed its text in the HTML |
| PrivateBin (`privatebin.net`) | nginx 1.30 | none — passes | |
| Anotepad (`anotepad.com`) | nginx 1.22 | none — passes | |
| Fuckingfast (`fuckingfast.net`) | Cloudflare | **challenged — 403 "Just a moment..."** | no resolver code; walked by the generic route, whose page recipe presses its download button once past the check |
| MegaUp (`megaup.net`) | plain nginx | none | mentioned in `hosts.md` as a host seen through the generic route; no `KNOWN` entry (see the main table) |

Haul also knows link shorteners, link protectors and mirror indexes by name (the
fixed `SHORTENERS` list in `generic.rs`), so a page's link to one is taken. It has
no code for them: their pages are walked. Each front page answered on 2026-12-17;
`ouo.io`, `ouo.press`, `linkjust.com` and `work.ink` answered with a check. Being on
the list says nothing of whether a walk reaches the end.

## What an answer means

On a site Haul has no code for, every request it makes (the download's own, its
try with Chrome's handshake, a lookup, a page read for its links) is judged by
the same table, `answer` in `generic.rs`. The first row that fits counts. A test
holds the table, and a new kind of answer does not compile without a place in it.

| Answer | Means | A download | A lookup |
| --- | --- | --- | --- |
| 429, whatever else it carries | too many requests | waits as `Retry-After` says, else 90 s; a day at most | says nothing |
| Any status with `cf-mitigated: challenge` | Cloudflare's check | Chrome's handshake, the embedded solver, then a browser | Chrome's handshake, then a browser |
| 202 with `x-amzn-waf-action: challenge`, 405 with `captcha` | AWS WAF's check, named as such | the same | the same |
| Both vendors' headers at once | a check, of no certain vendor | the same | the same |
| 503 | the host is busy | waits, as for 429 | says nothing |
| 202, 204 | a job still queued, or nothing | asked again shortly | says nothing; a page sent with a 202 is read |
| 404, 410 | nothing there | fails this link for now and is tried again later; a 404 to `HEAD` alone is asked once more with `GET` | gone |
| Other 5xx | the host's own trouble | fails this link for now | a name in its headers, if any |
| Other 4xx, `cf-mitigated: block` and an AWS action with another status included | refused, no check named | a browser opens the page | a name in its headers, if any |
| Below 400 | the file, or a page | taken; a page is searched for its gate | read |

What the embedded solver says of its own run is only logged. Whether it passed,
was refused, ran out of time or memory, or was cancelled, the address is asked
for once more and that answer is judged by the table. Cookies are handed on only
when the last page it saw was no check and no refusal. A download that is stopped
cancels its solve, and its place among the four is free once the solve has ended.

## Caveats

- Apex probes cannot see path-scoped rules: real file links on MediaFire,
  1fichier, Rapidgator and the family sites were not probed (no live ids), and
  a WAF rule scoped to `/download` or similar would hide from an apex scan.
- A clean apex also does not mean a clean path: `cf_clearance` encodes the
  tier solved (non-interactive < managed < interactive), so a path-scoped rule
  demanding a higher tier forces a fresh solve on top of it; Challenge
  Passage explicitly does not cover rate-limiting rules; and a solve earned
  in one Cloudflare zone does not carry a redirect into a different zone —
  Turnstile pre-clearance is accepted only on hostnames configured on the
  active zone.
- Arbitrary pasted links fall through to the generic route, where anything can
  appear at runtime; the solver seam keys on the check's own headers
  (`cf-mitigated` for Cloudflare; AWS WAF shapes route the same way). A
  DataDome/Akamai/Imperva/HUMAN page is named by its marks and its check page's
  header or deny line, and routed to a browser like any other page gate —
  recognition only, no solver attempt.
- "Unverified" gates above mean the download flow was not exercised, not that
  nothing stands there.
- Pages where a shield's script is merely embedded (the Datanodes, ControlC
  and MediaFire rows) can still be strictly gated with nothing visible
  client-side: the provider auto-injects a hidden response field
  (`cf-turnstile-response`, `g-recaptcha-response`, `h-captcha-response`)
  into the enclosing form, and the server checks it on `POST` with no
  JavaScript in sight. Scanning click/submit handlers can prove gating but
  never prove absence; the hidden field on a posting form is itself the
  marker.
- When live file links arrive, the unverified gates have a vocabulary to check
  against: a server-enforced wait shows up as `wait_required`-style JSON or
  `Retry-After`, or as a re-render with a rotated nonce that resets the
  countdown; XFileSharing-style forms advance `op=download1` → `download2`;
  ticketed downloads answer a `POST` with `202` + `job_id` and a poll/SSE
  endpoint. Minted links can expire per HTTP request (an open stream survives
  past `exp`; a resumed `Range` after `exp` does not, and a `302` back to the
  file page means "re-mint", not a loop), can be single-use (a `HEAD`
  preflight burns the nonce unless exempted), and can bind to IP or user
  agent.
- Throttled hosts throttle in identifiable shapes, and two of them cut
  against haul's defaults: a strict parallel-connection cap (free-tier
  lockers typically allow 1 stream per IP; an nginx `limit_conn` counts
  concurrent HTTP/2 streams too, so multiplexing does not evade it) turns
  `AT_ONCE = 32` into a `429`/`503`/`RST` source rather than a speedup;
  and `Accept-Ranges: none` (deliberate — range sockets are how a download
  manager multiplies a per-connection `limit_rate`) means `Range` requests
  answer with a full `200`, so pause/resume has nothing to anchor to. When
  a `429`/`503` arrives, honor `Retry-After` and back off past it: sticky
  rate limiters (`mitigation_timeout`, fail2ban-style ladders) reset the
  penalty TTL on every premature hit, so polling faster than the stated
  interval locks haul out indefinitely, and a proxy tarpit holding the
  socket open 5–30 s before answering is not a hung transfer.
- Not every rejection is a solvable challenge. A `403` carrying neither
  `cf-mitigated` nor a `cf_chl_opt` body is a WAF/rule block ("Sorry, you
  have been blocked") — there is nothing to solve, so the seam correctly
  stays out, but the failure reads as "site down" and the client becomes
  the suspect: haul's rustls stack emits a non-browser TLS fingerprint
  (hardcoded extension layout, no forgery), so fingerprint-side rules hit
  haul harder than a browser, and a curl-vs-browser differential on a
  benign path (`/robots.txt`) from the same IP separates IP-reputation
  blocks from fingerprint blocks. Below HTTP nothing is challenge-shaped
  at all: a silent `SYN` drop (~127 s of kernel retransmits), a `RST`
  after `ClientHello`, a TLS fatal alert, or a tarpit holding a connected
  socket all surface as bare transport errors — and a `RST` after the
  request was written does not prove an L4/TLS block (Akamai-style
  `Abort Connection`/`Tarpit` fire from L7 policy).
