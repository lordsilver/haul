//! Run headed Chromium on a non-interactive Win32 desktop. Its first window,
//! later contexts, and popups all belong to that desktop from creation.
//! The Haul UI and interactive WebViews remain on the caller's desktop.

use std::{
    ffi::OsStr,
    io,
    os::windows::{
        ffi::OsStrExt,
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
        process::ExitStatusExt,
    },
    path::Path,
    process::ExitStatus,
    ptr::null,
    sync::atomic::{AtomicU64, Ordering},
};

use windows_sys::Win32::{
    Foundation::{GENERIC_ALL, WAIT_OBJECT_0, WAIT_TIMEOUT},
    System::{
        StationsAndDesktops::{CloseDesktop, CreateDesktopW, HDESK},
        Threading::{
            CREATE_NO_WINDOW, CREATE_SUSPENDED, CreateProcessW, GetExitCodeProcess,
            PROCESS_INFORMATION, ResumeThread, STARTUPINFOW, TerminateProcess, WaitForSingleObject,
        },
    },
};

struct Desktop(HDESK);

// SAFETY: Only `CloseDesktop` uses the owned handle after launch. No thread
// in Haul attaches to this desktop.
unsafe impl Send for Desktop {}

impl Drop for Desktop {
    fn drop(&mut self) {
        // SAFETY: The handle came from `CreateDesktopW` and has a single owner.
        unsafe {
            CloseDesktop(self.0);
        }
    }
}

pub(super) struct Browser {
    process: OwnedHandle,
    _desktop: Desktop,
    pub(super) pid: u32,
}

/// Appends one argument quoted for Windows `CommandLineToArgvW` / MSVC CRT
/// parsing (doubling backslashes before quotes and escaping embedded quotes).
fn push_windows_arg(line: &mut Vec<u16>, arg: &OsStr) {
    const QUOTE: u16 = b'"' as u16;
    const BACKSLASH: u16 = b'\\' as u16;

    line.push(QUOTE);
    let mut backslashes = 0usize;
    for unit in arg.encode_wide() {
        if unit == BACKSLASH {
            backslashes += 1;
        } else if unit == QUOTE {
            for _ in 0..(backslashes * 2 + 1) {
                line.push(BACKSLASH);
            }
            line.push(QUOTE);
            backslashes = 0;
        } else {
            for _ in 0..backslashes {
                line.push(BACKSLASH);
            }
            backslashes = 0;
            line.push(unit);
        }
    }
    for _ in 0..(backslashes * 2) {
        line.push(BACKSLASH);
    }
    line.push(QUOTE);
}

impl Browser {
    pub(super) fn spawn(exe: &Path, args: &[String]) -> io::Result<(Self, super::WinJob)> {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let name = format!(
            "HaulBrowser-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        );
        let mut name: Vec<u16> = name.encode_utf16().chain([0]).collect();
        // SAFETY: A valid NUL-terminated name, default device, default security
        // descriptor, and a non-inheritable handle. Never switch desktops.
        let handle =
            unsafe { CreateDesktopW(name.as_ptr(), null(), null(), 0, GENERIC_ALL, null()) };
        if handle.is_null() {
            return Err(io::Error::last_os_error());
        }
        let desktop = Desktop(handle);
        let exe_wide: Vec<u16> = exe.as_os_str().encode_wide().chain([0]).collect();
        let mut line = Vec::new();
        push_windows_arg(&mut line, exe.as_os_str());
        for arg in args {
            line.push(b' ' as u16);
            push_windows_arg(&mut line, OsStr::new(arg));
        }
        line.push(0);

        let si = STARTUPINFOW {
            cb: size_of::<STARTUPINFOW>() as u32,
            lpDesktop: name.as_mut_ptr(),
            ..Default::default()
        };
        let mut pi = PROCESS_INFORMATION::default();
        // SAFETY: All buffers are NUL-terminated and live through the call.
        // `CreateProcessW` requires a writable command line and writes `pi`.
        if unsafe {
            CreateProcessW(
                exe_wide.as_ptr(),
                line.as_mut_ptr(),
                null(),
                null(),
                0,
                CREATE_SUSPENDED | CREATE_NO_WINDOW,
                null(),
                null(),
                &si,
                &mut pi,
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: The two handles are owned by the caller after success.
        let (process, thread) = unsafe {
            (
                OwnedHandle::from_raw_handle(pi.hProcess),
                OwnedHandle::from_raw_handle(pi.hThread),
            )
        };
        let browser = Self {
            process,
            _desktop: desktop,
            pid: pi.dwProcessId,
        };
        // Assign before resuming so even the earliest descendants join the job.
        let job = super::WinJob::holding(browser.process.as_raw_handle())
            .ok_or_else(io::Error::last_os_error)?;
        // SAFETY: The primary thread was created suspended and is still owned.
        if unsafe { ResumeThread(thread.as_raw_handle()) } == u32::MAX {
            return Err(io::Error::last_os_error());
        }
        Ok((browser, job))
    }

    pub(super) fn try_wait(&self) -> io::Result<Option<ExitStatus>> {
        let h = self.process.as_raw_handle();
        let mut code = 0;
        // SAFETY: A live process handle and writable exit code. Zero timeout.
        unsafe {
            match WaitForSingleObject(h, 0) {
                WAIT_TIMEOUT => Ok(None),
                WAIT_OBJECT_0 if GetExitCodeProcess(h, &mut code) != 0 => {
                    Ok(Some(ExitStatus::from_raw(code)))
                }
                _ => Err(io::Error::last_os_error()),
            }
        }
    }

    pub(super) fn terminate(&self) -> io::Result<()> {
        // SAFETY: Only the child created above can be targeted by this handle.
        if unsafe { TerminateProcess(self.process.as_raw_handle(), 1) } == 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    }
}

impl Drop for Browser {
    fn drop(&mut self) {
        if !matches!(self.try_wait(), Ok(Some(_))) {
            let _ = self.terminate();
        }
    }
}
