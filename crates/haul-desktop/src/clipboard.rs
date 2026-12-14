//! Adds links the user copies anywhere, while "Watch the clipboard" is on.
//! Only links to known hosts and to files are taken; see
//! `hosts::is_download_link`.

use haul_core::Engine;
use tauri::{AppHandle, Manager};

use crate::{MAIN, notify};

pub fn spawn(app: AppHandle, engine: Engine) {
    let started = std::thread::Builder::new()
        .name("clipboard".into())
        .spawn(move || watch(&app, &engine));
    if let Err(e) = started {
        tracing::error!("clipboard watcher: {e}");
    }
}

fn handle_copied(app: &AppHandle, engine: &Engine, text: String) {
    let (engine, app) = (engine.clone(), app.clone());
    tauri::async_runtime::spawn(async move {
        let added = engine.add_from_clipboard(&text);
        let count = added.added + added.merged;
        let focused = app
            .get_webview_window(MAIN)
            .is_some_and(|w| w.is_focused().unwrap_or(false));
        if count > 0 && !focused {
            let what = if count == 1 {
                "1 link".to_string()
            } else {
                format!("{count} links")
            };
            notify(
                &app,
                "Added from the clipboard",
                &format!("Haul took {what} you copied."),
            );
        }
    });
}

/// On Windows, uses a hidden message-only window with
/// `AddClipboardFormatListener` (`WM_CLIPBOARDUPDATE`) so watching the
/// clipboard causes zero idle wakeups and reacts immediately on copy.
#[cfg(windows)]
fn watch(app: &AppHandle, engine: &Engine) {
    use std::cell::RefCell;

    use windows_sys::Win32::{
        Foundation::{HWND, LPARAM, LRESULT, WPARAM},
        System::DataExchange::{AddClipboardFormatListener, RemoveClipboardFormatListener},
        UI::WindowsAndMessaging::{
            CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW,
            HWND_MESSAGE, MSG, RegisterClassW, TranslateMessage, WM_CLIPBOARDUPDATE, WNDCLASSW,
        },
    };

    struct Listener {
        app: AppHandle,
        engine: Engine,
        clipboard: Option<arboard::Clipboard>,
        last: Option<String>,
    }

    impl Listener {
        fn on_update(&mut self) {
            if !self.engine.watch_clipboard() {
                self.last = None;
                return;
            }
            if self.clipboard.is_none() {
                self.clipboard = arboard::Clipboard::new().ok();
            }
            let Some(text) = self.clipboard.as_mut().and_then(|c| c.get_text().ok()) else {
                // Non-text copy (e.g. an image): clear `last` so re-copying
                // the previous link afterwards is still detected.
                self.last = Some(String::new());
                return;
            };
            if self.last.as_deref() == Some(text.as_str()) {
                return;
            }
            self.last = Some(text.clone());
            handle_copied(&self.app, &self.engine, text);
        }
    }

    thread_local! {
        static LISTENER: RefCell<Option<Listener>> = const { RefCell::new(None) };
    }

    unsafe extern "system" fn wnd_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        if msg == WM_CLIPBOARDUPDATE {
            LISTENER.with(|slot| {
                if let Some(listener) = slot.borrow_mut().as_mut() {
                    listener.on_update();
                }
            });
            return 0;
        }
        // SAFETY: forwards unhandled window messages to the default handler.
        unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
    }

    let class: Vec<u16> = "HaulClipboardWatcher\0".encode_utf16().collect();
    // SAFETY: zero-initialized `WNDCLASSW` with static `wnd_proc` and NUL-terminated class name.
    let mut wc: WNDCLASSW = unsafe { std::mem::zeroed() };
    wc.lpfnWndProc = Some(wnd_proc);
    wc.lpszClassName = class.as_ptr();
    // SAFETY: registers the message-only window class for this process.
    let registered = unsafe { RegisterClassW(&wc) };
    if registered == 0 {
        tracing::warn!(
            "clipboard RegisterClassW failed: {}; falling back to polling",
            std::io::Error::last_os_error()
        );
        watch_poll(app, engine);
        return;
    }
    // SAFETY: creates a message-only window (`HWND_MESSAGE`) on this thread.
    let hwnd = unsafe {
        CreateWindowExW(
            0,
            class.as_ptr(),
            std::ptr::null(),
            0,
            0,
            0,
            0,
            0,
            HWND_MESSAGE,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null(),
        )
    };
    if hwnd.is_null() {
        tracing::warn!(
            "clipboard CreateWindowExW failed: {}; falling back to polling",
            std::io::Error::last_os_error()
        );
        watch_poll(app, engine);
        return;
    }
    // SAFETY: `hwnd` is a valid window created on this thread.
    if unsafe { AddClipboardFormatListener(hwnd) } == 0 {
        tracing::warn!(
            "clipboard AddClipboardFormatListener failed: {}; falling back to polling",
            std::io::Error::last_os_error()
        );
        // SAFETY: destroys the window created above.
        unsafe { DestroyWindow(hwnd) };
        watch_poll(app, engine);
        return;
    }

    LISTENER.with(|slot| {
        *slot.borrow_mut() = Some(Listener {
            app: app.clone(),
            engine: engine.clone(),
            clipboard: None,
            last: None,
        });
    });

    // SAFETY: standard Win32 message loop for `hwnd` on this thread.
    let mut msg: MSG = unsafe { std::mem::zeroed() };
    while unsafe { GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) } > 0 {
        unsafe {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
    LISTENER.with(|slot| *slot.borrow_mut() = None);
    // SAFETY: removes the clipboard listener and destroys the message-only window.
    unsafe {
        RemoveClipboardFormatListener(hwnd);
        DestroyWindow(hwnd);
    }
}

#[cfg(not(windows))]
fn watch(app: &AppHandle, engine: &Engine) {
    watch_poll(app, engine);
}

fn watch_poll(app: &AppHandle, engine: &Engine) {
    use std::time::Duration;

    let mut clipboard: Option<arboard::Clipboard> = None;
    let mut settings = engine.watch_settings();
    // What was on the clipboard last; `None` while the watch is off, so text
    // copied before it was turned on is not taken.
    let mut last: Option<String> = None;
    loop {
        if !engine.watch_clipboard() {
            last = None;
            // Park until settings change instead of polling while disabled.
            if tauri::async_runtime::block_on(settings.changed()).is_err() {
                return;
            }
            continue;
        }
        std::thread::sleep(Duration::from_millis(700));
        if !engine.watch_clipboard() {
            last = None;
            continue;
        }
        if clipboard.is_none() {
            clipboard = arboard::Clipboard::new().ok();
        }
        let Some(text) = clipboard.as_mut().and_then(|c| c.get_text().ok()) else {
            // Non-text copy: reset `last` to empty so re-copying the previous
            // link afterwards is still detected.
            last = Some(String::new());
            continue;
        };
        let new = last.as_ref().is_some_and(|previous| *previous != text);
        last = Some(text.clone());
        if !new {
            continue;
        }
        handle_copied(app, engine, text);
    }
}
