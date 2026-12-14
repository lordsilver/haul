use std::any::Any;
use std::cell::Cell;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

pub const DEFAULT_PROFILE: &str = "mac";

const EMBEDDED: &[(&str, &str)] = &[
    (
        "audio-triangle-compressor.json",
        include_str!("../profiles/mac/audio-triangle-compressor.json"),
    ),
    (
        "canvas-chrome-158-linux.json",
        include_str!("../profiles/mac/canvas-chrome-158-linux.json"),
    ),
    (
        "computed-style-chrome-158.json",
        include_str!("../profiles/mac/computed-style-chrome-158.json"),
    ),
    (
        "font-metrics-linux.json",
        include_str!("../profiles/mac/font-metrics-linux.json"),
    ),
    (
        "fonts-linux.json",
        include_str!("../profiles/mac/fonts-linux.json"),
    ),
    (
        "keyboard-layout-us.json",
        include_str!("../profiles/mac/keyboard-layout-us.json"),
    ),
    (
        "layout-chrome-158-linux.json",
        include_str!("../profiles/mac/layout-chrome-158-linux.json"),
    ),
    ("machine.json", include_str!("../profiles/mac/machine.json")),
    (
        "navigator.json",
        include_str!("../profiles/mac/navigator.json"),
    ),
    ("plugins.json", include_str!("../profiles/mac/plugins.json")),
    ("profile.json", include_str!("../profiles/mac/profile.json")),
    (
        "realm-shape.json",
        include_str!("../profiles/mac/realm-shape.json"),
    ),
    (
        "user-agent-data.json",
        include_str!("../profiles/mac/user-agent-data.json"),
    ),
    (
        "webgl-chrome-158-llvmpipe.json",
        include_str!("../profiles/mac/webgl-chrome-158-llvmpipe.json"),
    ),
    (
        "webgl-interface.json",
        include_str!("../profiles/mac/webgl-interface.json"),
    ),
    (
        "webrtc-chrome-158.json",
        include_str!("../profiles/mac/webrtc-chrome-158.json"),
    ),
];

#[derive(Clone, Copy)]
pub enum Slot {
    Constants,
    Profile,
    RealmShape,
    Shape,
    BindingValues,
    StyleNames,
    StyleSet,
    Layout,
    Canvas,
    CssValues,
    Plugins,
    KeyboardLayout,
    Audio,
    FontMetrics,
    Fonts,
    Webrtc,
    Webgl,
    WebglInterface,
}

const SLOTS: usize = Slot::WebglInterface as usize + 1;

/// One machine directory and everything derived from it. Loaded once per directory and kept
/// for the life of the process, so sessions on different machines run side by side and each
/// derived table is parsed once per machine rather than once per solve.
pub struct Machine {
    directory: Option<PathBuf>,
    slots: [OnceLock<Box<dyn Any + Send + Sync>>; SLOTS],
}

impl Machine {
    pub fn name(&self) -> String {
        self.directory
            .as_ref()
            .and_then(|path| path.file_name())
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| DEFAULT_PROFILE.into())
    }

    pub fn raw(&self, name: &str) -> Option<String> {
        self.directory
            .as_ref()
            .map(|path| path.join(name))
            .and_then(|path| std::fs::read_to_string(path).ok())
            .or_else(|| embedded(name).map(str::to_string))
    }

    pub fn memo<T: Any + Send + Sync>(&self, slot: Slot, init: impl FnOnce() -> T) -> &T {
        self.slots[slot as usize]
            .get_or_init(|| Box::new(init()))
            .downcast_ref::<T>()
            .expect("machine slot holds one type")
    }

    pub fn value(&'static self, key: &str) -> Option<&'static serde_json::Value> {
        self.memo(Slot::Constants, || {
            parsed_from(self, "machine.json").unwrap_or(serde_json::Value::Null)
        })
        .get(key)
    }
}

static LOADED: Mutex<Vec<&'static Machine>> = Mutex::new(Vec::new());

pub fn load(directory: Option<&Path>) -> &'static Machine {
    let mut loaded = LOADED
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(machine) = loaded
        .iter()
        .find(|machine| machine.directory.as_deref() == directory)
    {
        return machine;
    }
    let machine: &'static Machine = Box::leak(Box::new(Machine {
        directory: directory.map(Path::to_path_buf),
        slots: std::array::from_fn(|_| OnceLock::new()),
    }));
    loaded.push(machine);
    machine
}

pub fn default_machine() -> &'static Machine {
    static DEFAULT: OnceLock<&'static Machine> = OnceLock::new();
    DEFAULT.get_or_init(|| load(None))
}

thread_local! {
  static ACTIVE: Cell<Option<&'static Machine>> = const { Cell::new(None) };
}

pub(crate) fn enter(machine: &'static Machine) {
    ACTIVE.with(|active| active.set(Some(machine)));
}

pub fn active() -> &'static Machine {
    ACTIVE.with(Cell::get).unwrap_or_else(default_machine)
}

pub fn memo<T: Any + Send + Sync>(slot: Slot, init: impl FnOnce() -> T) -> &'static T {
    active().memo(slot, init)
}

pub fn name() -> String {
    active().name()
}

fn embedded(name: &str) -> Option<&'static str> {
    EMBEDDED
        .iter()
        .find(|(key, _)| *key == name)
        .map(|(_, text)| *text)
}

pub fn raw(name: &str) -> Option<String> {
    active().raw(name)
}

fn parsed_from(machine: &Machine, name: &str) -> Option<serde_json::Value> {
    machine.raw(name).map(|text| {
        serde_json::from_str(&text).unwrap_or_else(|error| panic!("machine file {name}: {error}"))
    })
}

pub fn file(name: &str) -> serde_json::Value {
    parsed_from(active(), name).unwrap_or_else(|| panic!("machine file {name} missing"))
}

fn cached(slot: Slot, name: &'static str) -> &'static serde_json::Value {
    let machine = active();
    machine.memo(slot, || {
        parsed_from(machine, name).unwrap_or(serde_json::Value::Null)
    })
}

pub fn value(key: &str) -> Option<&'static serde_json::Value> {
    active().value(key)
}

pub fn profile() -> Option<&'static serde_json::Value> {
    let value = cached(Slot::Profile, "profile.json");
    (!value.is_null()).then_some(value)
}

pub fn realm_shape() -> Option<&'static serde_json::Value> {
    let value = cached(Slot::RealmShape, "realm-shape.json");
    (!value.is_null()).then_some(value)
}

pub fn shape_value(section: &str, name: &str) -> Option<&'static serde_json::Value> {
    realm_shape()?[section]
        .as_array()?
        .iter()
        .find(|entry| entry[0] == name && entry[1] == "v")
        .map(|entry| &entry[2])
}

pub fn window(key: &str, recorded: f64) -> f64 {
    if let Some(identity) = crate::session::current().identity.as_ref()
        && let Some(value) = identity.window_metric(key)
    {
        return value;
    }
    profile()
        .and_then(|profile| profile["window"][key].as_f64())
        .unwrap_or(recorded)
}

pub fn window_position(key: &str) -> f64 {
    if let Some(identity) = crate::session::current().identity.as_ref()
        && let Some(value) = identity.window_position(key)
    {
        return value;
    }
    value("windowPosition")
        .and_then(|value| value[key].as_f64())
        .unwrap_or(10.0)
}

#[cfg(test)]
mod tests {
    use super::{default_machine, load, value};
    use crate::session::{self, Session};

    #[test]
    fn sessions_read_their_own_machine_directory() {
        let directory = std::env::temp_dir().join(format!(
            "cloudflare-challenge-solver-machine-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&directory).unwrap();
        std::fs::write(
            directory.join("machine.json"),
            r#"{"timeZone":"America/Chicago"}"#,
        )
        .unwrap();
        let custom = load(Some(&directory));
        assert!(
            std::ptr::eq(custom, load(Some(&directory))),
            "a directory loads once"
        );
        let read = |machine: &'static super::Machine| {
            std::thread::spawn(move || {
                session::enter(Session::on_machine(1, None, machine, None));
                (
                    super::name(),
                    value("timeZone")
                        .and_then(|zone| zone.as_str())
                        .map(str::to_string),
                )
            })
            .join()
            .unwrap()
        };
        let (custom_name, custom_zone) = read(custom);
        let (default_name, default_zone) = read(default_machine());
        assert_eq!(custom_zone.as_deref(), Some("America/Chicago"));
        assert_ne!(custom_zone, default_zone);
        assert_eq!(default_name, super::DEFAULT_PROFILE);
        assert!(custom_name.starts_with("cloudflare-challenge-solver-machine-"));
        std::fs::remove_dir_all(&directory).unwrap();
    }
}
