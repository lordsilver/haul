use crate::drift::Sample;
use crate::identity::Identity;
use crate::transport::{Exit, Jar};
use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::time::Duration;

pub struct Session {
    pub seed: u64,
    pub drift: Sample,
    pub identity: Option<Identity>,
    pub jar: Arc<Mutex<Jar>>,
    pub machine: &'static crate::machine::Machine,
    pub time_zone: Option<String>,
    exit: RwLock<Option<Exit>>,
    halt: OnceLock<Halt>,
    cancel: OnceLock<Arc<AtomicBool>>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Halt {
    HeapExhausted,
    Cancelled,
    NetworkStalled { host: String, limit: Duration },
}

impl Session {
    pub fn new(seed: u64, identity: Option<Identity>) -> Arc<Session> {
        Session::on_machine(seed, identity, crate::machine::default_machine(), None)
    }

    /// A session on its own machine directory and time zone. Every thread that enters it sees
    /// that machine's recorded files and that zone as the ICU default, so sessions on different
    /// machines and zones solve concurrently in one process.
    pub fn on_machine(
        seed: u64,
        identity: Option<Identity>,
        machine: &'static crate::machine::Machine,
        time_zone: Option<String>,
    ) -> Arc<Session> {
        Arc::new(Session {
            seed,
            drift: Sample::now(seed),
            identity,
            jar: Arc::new(Mutex::new(Jar::new())),
            machine,
            time_zone,
            exit: RwLock::new(None),
            halt: OnceLock::new(),
            cancel: OnceLock::new(),
        })
    }

    pub fn record_exit(&self, exit: Exit) {
        if let Ok(mut slot) = self.exit.write() {
            *slot = Some(exit);
        }
    }

    pub fn exit(&self) -> Option<Exit> {
        self.exit.read().ok().and_then(|slot| slot.clone())
    }

    pub fn halt(&self, reason: Halt) {
        let _ = self.halt.set(reason);
    }

    pub fn halted(&self) -> Option<Halt> {
        self.halt
            .get()
            .cloned()
            .or_else(|| self.cancelled().then_some(Halt::Cancelled))
    }

    pub fn set_cancel(&self, flag: Arc<AtomicBool>) {
        let _ = self.cancel.set(flag);
    }

    fn cancelled(&self) -> bool {
        self.cancel
            .get()
            .is_some_and(|flag| flag.load(Ordering::Relaxed))
    }
}

thread_local! {
  static CURRENT: RefCell<Option<Arc<Session>>> = const { RefCell::new(None) };
}

pub fn enter(session: Arc<Session>) {
    crate::machine::enter(session.machine);
    zone::enter(session.time_zone.as_deref());
    CURRENT.with(|current| *current.borrow_mut() = Some(session));
}

/// Per-thread ICU default time zone.
///
/// V8 reads the zone through `icu::TimeZone::createDefault()` (the per-isolate Date cache,
/// `Intl.DateTimeFormat` without a timeZone option, `Date.prototype.toLocale*String`), and ICU
/// keeps a single process-wide default. Linking with `-Wl,--wrap=<WRAPPED_SYMBOL>` routes every
/// one of those reads to `__wrap_...` below, which answers with the zone of the session entered
/// on the calling thread. Without the wrap the zone stays process wide and the first one wins.
///
/// Windows cannot link the wrap: MSVC's linker has no `--wrap`, and the v8 Windows build exports
/// its ICU symbols MSVC-mangled (`?createDefault@TimeZone@icu_78@@...`), not the Itanium
/// `_ZN6icu_78...` names below. The zone therefore stays process wide there, which is the no-wrap
/// path this module already describes: the first claimed zone becomes the default and a
/// conflicting one is refused.
pub mod zone {
    use std::cell::RefCell;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Mutex, OnceLock};

    pub const WRAPPED_SYMBOL: &str = "_ZN6icu_788TimeZone13createDefaultEv";

    thread_local! {
      static ZONE: RefCell<Option<Vec<u16>>> = const { RefCell::new(None) };
    }

    static WRAPPED: AtomicBool = AtomicBool::new(false);
    static PROCESS_ZONE: Mutex<Option<String>> = Mutex::new(None);

    #[cfg(not(windows))]
    mod wrap {
        use std::ffi::c_void;
        use std::mem::MaybeUninit;
        use std::sync::atomic::Ordering;

        use super::{WRAPPED, ZONE};

        #[repr(C, align(16))]
        struct UnicodeStringStorage([u8; 128]);

        unsafe extern "C" {
            #[link_name = "__real__ZN6icu_788TimeZone13createDefaultEv"]
            fn real_create_default() -> *mut c_void;
            #[link_name = "_ZN6icu_788TimeZone14createTimeZoneERKNS_13UnicodeStringE"]
            fn create_time_zone(id: *const c_void) -> *mut c_void;
            #[link_name = "_ZN6icu_7813UnicodeStringC1EPKDsi"]
            fn unicode_string_new(this: *mut c_void, text: *const u16, length: i32);
            #[link_name = "_ZN6icu_7813UnicodeStringD1Ev"]
            fn unicode_string_drop(this: *mut c_void);
        }

        #[unsafe(no_mangle)]
        pub extern "C" fn __wrap__ZN6icu_788TimeZone13createDefaultEv() -> *mut c_void {
            WRAPPED.store(true, Ordering::Relaxed);
            let zone = ZONE.with(|zone| zone.borrow().as_ref().map(|id| unsafe { create(id) }));
            match zone {
                Some(created) if !created.is_null() => created,
                _ => unsafe { real_create_default() },
            }
        }

        unsafe fn create(id: &[u16]) -> *mut c_void {
            let mut storage = MaybeUninit::<UnicodeStringStorage>::uninit();
            let text = storage.as_mut_ptr().cast::<c_void>();
            unsafe {
                unicode_string_new(text, id.as_ptr(), id.len() as i32);
                let zone = create_time_zone(text);
                unicode_string_drop(text);
                zone
            }
        }
    }

    unsafe extern "C" {
        #[link_name = "ucal_getDefaultTimeZone_78"]
        fn ucal_get_default_time_zone(result: *mut u16, capacity: i32, status: *mut i32) -> i32;
    }

    pub(crate) fn enter(zone: Option<&str>) {
        ZONE.with(|slot| *slot.borrow_mut() = zone.map(|zone| zone.encode_utf16().collect()));
    }

    /// The ICU default zone as seen from this thread.
    pub fn current() -> String {
        let mut buffer = [0u16; 128];
        let mut status = 0i32;
        let length = unsafe {
            ucal_get_default_time_zone(buffer.as_mut_ptr(), buffer.len() as i32, &mut status)
        };
        String::from_utf16_lossy(&buffer[..length.clamp(0, buffer.len() as i32) as usize])
    }

    /// Whether this binary was linked with the wrap, so zones are per thread.
    pub fn per_thread() -> bool {
        static PROBED: OnceLock<bool> = OnceLock::new();
        *PROBED.get_or_init(|| {
            current();
            WRAPPED.load(Ordering::Relaxed)
        })
    }

    /// Makes `zone` usable by a session. With the wrap any number of zones coexist; without it
    /// the first zone becomes the process default and a different one is refused.
    pub fn claim(zone: &str) -> Result<(), String> {
        if per_thread() {
            return Ok(());
        }
        let mut active = PROCESS_ZONE
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        if let Some(current) = active.as_deref() {
            if current != zone {
                return Err(format!(
                    "time zone is process wide (link with -Wl,--wrap={WRAPPED_SYMBOL} for one per session): {current} is already active, {zone} was asked for"
                ));
            }
            return Ok(());
        }
        if !v8::icu::set_default_time_zone(zone) {
            return Err(format!("time zone {zone} is unknown to ICU"));
        }
        *active = Some(zone.to_string());
        Ok(())
    }
}

pub fn try_current() -> Option<Arc<Session>> {
    CURRENT.with(|current| {
        current
            .try_borrow()
            .ok()
            .and_then(|session| session.clone())
    })
}

pub fn current_halted() -> bool {
    CURRENT.with(|current| {
        current
            .borrow()
            .as_ref()
            .is_some_and(|session| session.halt.get().is_some() || session.cancelled())
    })
}

pub fn current() -> Arc<Session> {
    CURRENT.with(|current| {
        if let Some(session) = current.borrow().as_ref() {
            return session.clone();
        }
        let session = Session::new(crate::drift::profile_seed(), None);
        *current.borrow_mut() = Some(session.clone());
        session
    })
}

#[cfg(test)]
mod tests {
    use super::{Session, current, enter};
    use crate::identity;

    #[test]
    fn sessions_are_per_thread() {
        let first = Session::new(11, identity::synthesise(11, true, None));
        let second = Session::new(22, identity::synthesise(22, true, None));
        let left = {
            let session = first.clone();
            std::thread::spawn(move || {
                enter(session);
                let identity = current().identity.clone().expect("identity");
                (
                    current().seed,
                    identity.gpu,
                    identity.screen,
                    crate::drift::battery().level,
                )
            })
            .join()
            .expect("thread")
        };
        let right = {
            let session = second.clone();
            std::thread::spawn(move || {
                enter(session);
                let identity = current().identity.clone().expect("identity");
                (
                    current().seed,
                    identity.gpu,
                    identity.screen,
                    crate::drift::battery().level,
                )
            })
            .join()
            .expect("thread")
        };
        assert_eq!(left.0, 11);
        assert_eq!(right.0, 22);
        assert_ne!((left.1, left.2), (right.1, right.2));
    }

    #[test]
    fn a_thread_without_a_session_gets_a_default_one() {
        std::thread::spawn(|| {
            let session = current();
            assert!(session.identity.is_none());
            assert_eq!(session.seed, crate::drift::profile_seed());
            assert!(session.exit().is_none());
        })
        .join()
        .expect("thread");
    }
}
