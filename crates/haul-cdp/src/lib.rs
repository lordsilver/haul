//! Async, multiplexed Chrome DevTools Protocol (CDP) driver for Haul.
//!
//! Designed around four invariants so browser passes stay fast, lightweight,
//! and engine-agnostic (Obscura stealth and Chromium/Edge alike):
//!
//! - **One daemon, many isolated contexts:** a single long-lived browser
//!   process hosts concurrent passes via `Target.createBrowserContext`,
//!   replacing per-site OS processes and `--user-data-dir` profile locks.
//! - **One WebSocket, event-driven:** a single async `tokio-tungstenite`
//!   connection multiplexes requests by `id` and routes events by `sessionId`
//!   without blocking OS threads or 200 ms poll loops.
//! - **JSON cookie persistence:** per-site cookies are restored and saved via
//!   `Network.setCookies` / `Network.getCookies`, giving lightweight cookie
//!   continuity across restarts on any CDP engine.
//! - **Check-quiet, pure-CDP `DOM.*` probing:** DOM queries and geometry run
//!   through `DOM.getDocument`, `DOM.querySelectorAll`, `DOM.getAttributes`,
//!   and `DOM.getBoxModel` with zero page-world `document.querySelector` calls,
//!   avoiding anti-bot lookup traps even on engines without isolated worlds.

pub mod client;
pub mod cookies;
pub mod daemon;
pub mod listing;
pub mod probe;
pub mod walk;

pub use client::{
    CdpClient, CdpEvent, CdpSession, DownloadWillBegin, EventInterest, FetchAction, Resources,
    TargetInfo, context_pages_from_value, parse_download_will_begin,
};
pub use cookies::{CookieJar, StoredCookie, session_clearance_lines, session_cookie_header_for};
pub use daemon::{
    BrowserDaemon, CancelSignal, DaemonConfig, DaemonPool, EngineKind, FallbackCache, OpenError,
    PassContext, block_on, discover_obscura, obscura_fallback, pass_clearance,
    pass_clearance_cancellable, shared_pool,
};
pub use listing::{ListingOutcome, PageLinks, pass_listing, pass_listing_cancellable};
pub use probe::{CheckOutcome, CheckboxGateState, Rect};
pub use walk::{
    StepCandidate, WalkConfig, WalkEventTracker, WalkOutcome, pass_walk, pass_walk_cancellable,
};
