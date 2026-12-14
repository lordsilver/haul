//! The tray icon: the app keeps downloading while its window is closed.

use std::time::Duration;

use haul_core::Engine;
use tauri::{
    AppHandle,
    menu::{Menu, MenuItem, PredefinedMenuItem},
    tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent},
};

use crate::show_main;

pub fn create(app: &AppHandle, engine: &Engine) -> tauri::Result<()> {
    let pause_label = |paused| if paused { "Resume all" } else { "Pause all" };
    // A pause is kept across restarts, so the menu may start on Resume.
    let paused = engine.paused();
    let show = MenuItem::with_id(app, "show", "Show Haul", true, None::<&str>)?;
    let pause = MenuItem::with_id(app, "pause", pause_label(paused), true, None::<&str>)?;
    let quit = MenuItem::with_id(app, "quit", "Quit Haul", true, None::<&str>)?;
    let menu = Menu::with_items(
        app,
        &[&show, &pause, &PredefinedMenuItem::separator(app)?, &quit],
    )?;
    let toggle = engine.clone();
    let mut builder = TrayIconBuilder::with_id("main")
        .tooltip("Haul")
        .menu(&menu)
        .show_menu_on_left_click(false)
        .on_menu_event(move |app, event| match event.id.as_ref() {
            "show" => show_main(app),
            "pause" => toggle.set_paused(!toggle.paused()),
            "quit" => app.exit(0),
            _ => {}
        })
        .on_tray_icon_event(|tray, event| {
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } = event
            {
                show_main(tray.app_handle());
            }
        });
    if let Some(icon) = app.default_window_icon() {
        builder = builder.icon(icon.clone());
    }
    let tray = builder.build(app)?;

    let engine = engine.clone();
    let mut changes = engine.watch();
    tauri::async_runtime::spawn(async move {
        let mut shown = (String::new(), paused);
        loop {
            let s = engine.activity();
            let tip = if s.downloading == 0 {
                "Haul".to_string()
            } else {
                format!(
                    "Haul: {} downloading at {:.1} MB/s",
                    s.downloading,
                    s.speed / 1e6
                )
            };
            if tip != shown.0 {
                let _ = tray.set_tooltip(Some(&tip));
            }
            if s.paused != shown.1 {
                let _ = pause.set_text(pause_label(s.paused));
            }
            shown = (tip, s.paused);
            if s.downloading == 0 {
                if changes.changed().await.is_err() {
                    return;
                }
            } else {
                tokio::select! {
                    changed = changes.changed() => if changed.is_err() { return },
                    () = tokio::time::sleep(Duration::from_secs(2)) => {}
                }
            }
        }
    });
    Ok(())
}
