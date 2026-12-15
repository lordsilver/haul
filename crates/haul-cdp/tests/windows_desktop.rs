//! Native Windows regression test for the background browser's window placement.
#![cfg(windows)]

use std::time::Duration;

use haul_cdp::{BrowserDaemon, DaemonConfig};
use serde_json::json;
use windows_sys::Win32::{
    Foundation::{HWND, LPARAM},
    UI::WindowsAndMessaging::{EnumWindows, GetWindowThreadProcessId, IsWindowVisible},
};

fn assert_off_desktop(pid: u32) {
    unsafe extern "system" fn check(window: HWND, param: LPARAM) -> i32 {
        // SAFETY: `EnumWindows` runs synchronously with a pointer to our pair.
        let (pid, visible) = unsafe { &mut *(param as *mut (u32, usize)) };
        let mut owner = 0;
        // SAFETY: Windows supplied the `HWND`. The output lives through the call.
        unsafe {
            GetWindowThreadProcessId(window, &mut owner);
            if owner == *pid && IsWindowVisible(window) != 0 {
                *visible += 1;
            }
        }
        1
    }
    let mut result = (pid, 0usize);
    // SAFETY: The pair is exclusively accessed by `check` during enumeration.
    assert_ne!(
        unsafe { EnumWindows(Some(check), std::ptr::from_mut(&mut result) as LPARAM) },
        0
    );
    assert_eq!(result.1, 0, "browser window on the interactive desktop");
}

#[tokio::test]
async fn chromium_contexts_and_popup_stay_on_private_desktop() {
    let Some(exe) = std::env::var_os("HAUL_CHROMIUM") else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let daemon = BrowserDaemon::new(DaemonConfig::chromium(
        exe,
        dir.path().join("cookies"),
        dir.path().join("Example Profile"),
    ));
    let client = daemon.client().await.unwrap();
    let pid = daemon.pid().unwrap();
    assert_off_desktop(pid);
    let mut tabs = Vec::new();
    for i in 0..6 {
        let tab = daemon
            .open_pass(&format!("site{i}.example"), None)
            .await
            .unwrap();
        assert_off_desktop(pid);
        tabs.push(tab);
    }
    let first = &tabs[0];
    let result = first
        .session()
        .call(
            "Runtime.evaluate",
            json!({
                "expression": "window.open('about:blank','_blank','width=350,height=250'); [innerWidth,innerHeight,document.visibilityState]",
                "userGesture": true,
                "returnByValue": true,
            }),
        )
        .await
        .unwrap();
    let viewport = &result["result"]["value"];
    println!("viewport={viewport}");
    assert!(viewport[0].as_u64().unwrap() > 0 && viewport[1].as_u64().unwrap() > 0);
    assert_eq!(viewport[2], "visible");
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            assert_off_desktop(pid);
            let targets = client.call("Target.getTargets", json!({})).await.unwrap();
            let pages = targets["targetInfos"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|t| {
                    t["browserContextId"] == first.browser_context_id() && t["type"] == "page"
                })
                .count();
            if pages >= 2 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("expected a real popup in the first context");
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_off_desktop(pid);
    for tab in tabs {
        tab.finish().await.unwrap();
    }
    assert_off_desktop(pid);
    daemon.shutdown().await;
    assert!(!daemon.is_running());
}
