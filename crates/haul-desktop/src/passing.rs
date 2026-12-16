//! Pages Haul passes by itself: the engine says which page goes next
//! ([`Engine::plan_passes`]) and which passes to stop, and this opens them
//! out of sight ([`Browser::pass`]). The engine sends a page that wanted a
//! person back here on its timer ([`Engine::page_wants_person`]), unless they
//! have it open.

use std::{sync::Arc, time::Duration};

use haul_core::{Browsing, Engine};

use crate::browser::Browser;

pub fn spawn(engine: Engine, browser: Arc<Browser>) {
    let mut changes = engine.watch();
    let pass_ended = browser.pass_ended();
    tauri::async_runtime::spawn(async move {
        loop {
            let out_of_sight = browser.passing_out_of_sight();
            let plan = engine.plan_passes(&Browsing {
                out_of_sight: &out_of_sight,
                with_person: &|id| browser.person_has_page(id),
                has_page: &|id| browser.is_passing(id),
            });
            for id in plan.abandon {
                browser.abandon(&id);
            }
            // A pass that cannot start asks the person rather than leaving
            // the row passing for good.
            if let Some((id, page)) = plan.start {
                if let Err(e) = browser.pass(&id, &page) {
                    tracing::warn!(item = %id, "opening {page}: {e}");
                    engine.page_not_passed(&id, &e);
                }
                // The browser registers its handle synchronously. Fill
                // another free site's slot without waiting for a change.
                continue;
            }
            // Wake immediately when a background pass or interactive window
            // finishes closing (`pass_ended`) so newly freed slots or sites
            // start without waiting on a fallback poll timeout.
            let immediate = if plan.waiting_on_budget {
                tokio::select! {
                    biased;
                    () = pass_ended.notified() => true,
                    changed = changes.changed() => {
                        if changed.is_err() { return; }
                        false
                    }
                    () = tokio::time::sleep(Duration::from_millis(250)) => true,
                }
            } else if !out_of_sight.is_empty() || plan.has_waiting {
                tokio::select! {
                    biased;
                    () = pass_ended.notified() => true,
                    changed = changes.changed() => {
                        if changed.is_err() { return; }
                        false
                    }
                    () = tokio::time::sleep(plan.recheck_after.unwrap_or(Duration::from_secs(5)).min(Duration::from_secs(5))) => true,
                }
            } else if let Some(wait) = plan.recheck_after {
                tokio::select! {
                    biased;
                    () = pass_ended.notified() => true,
                    changed = changes.changed() => {
                        if changed.is_err() { return; }
                        false
                    }
                    () = tokio::time::sleep(wait.max(Duration::from_millis(50))) => true,
                }
            } else {
                tokio::select! {
                    biased;
                    () = pass_ended.notified() => true,
                    changed = changes.changed() => {
                        if changed.is_err() { return; }
                        false
                    }
                }
            };
            if !immediate {
                tokio::time::sleep(Duration::from_millis(75)).await;
            }
        }
    });
}
