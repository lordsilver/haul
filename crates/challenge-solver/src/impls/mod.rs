pub mod audio;
pub mod canvas;
pub mod collections;
pub mod css;
pub mod css_values;
pub mod device;
pub mod document;
pub mod events;
pub mod frames;
pub mod geometry;
pub mod html_elements;
pub mod interact;
pub mod layout;
pub mod location;
pub mod media;
pub mod misc;
pub mod mutation;
pub mod navigator;
pub mod network;
pub mod node;
pub mod performance;
pub mod pow;
pub mod scripts;
pub mod text_metrics;
pub mod trace;
pub mod trusted_types;
pub mod util;
pub mod webgl;
pub mod webrtc;
pub mod window;
pub mod worker;
pub mod worker_thread;

use crate::bindings::{Handler, Kind, v8_str};
use crate::h;
use crate::host::{self, Backing};
use std::collections::HashMap;
use std::sync::OnceLock;

pub type Entry = (&'static str, &'static str, Kind, Handler);

pub struct DomExceptionData {
    pub name: String,
    pub message: String,
}

fn exception_code(name: &str) -> u16 {
    match name {
        "IndexSizeError" => 1,
        "HierarchyRequestError" => 3,
        "WrongDocumentError" => 4,
        "InvalidCharacterError" => 5,
        "NoModificationAllowedError" => 7,
        "NotFoundError" => 8,
        "NotSupportedError" => 9,
        "InvalidStateError" => 11,
        "SyntaxError" => 12,
        "InvalidModificationError" => 13,
        "NamespaceError" => 14,
        "InvalidAccessError" => 15,
        "TypeMismatchError" => 17,
        "SecurityError" => 18,
        "NetworkError" => 19,
        "AbortError" => 20,
        "URLMismatchError" => 21,
        "QuotaExceededError" => 22,
        "TimeoutError" => 23,
        "InvalidNodeTypeError" => 24,
        "DataCloneError" => 25,
        _ => 0,
    }
}

h!(dom_exception_constructor(scope, args, rv) {
  let message = if args.length() > 0 && !args.get(0).is_undefined() { util::arg_string(scope, args, 0)? } else { String::new() };
  let name = if args.length() > 1 && !args.get(1).is_undefined() { util::arg_string(scope, args, 1)? } else { "Error".into() };
  let this = args.this();
  host::adopt_this(scope, this, Backing::Data(Box::new(DomExceptionData { name, message })));
  let stack_message = v8_str(scope, "");
  let error = v8::Exception::error(scope, stack_message);
  if let Some(error) = error.to_object(scope)
    && let Some(stack) = util::get_prop(scope, error, "stack") {
      let header = this.to_rust_string_lossy(scope);
      let text = stack.to_rust_string_lossy(scope);
      let frames: Vec<&str> = text.lines().skip(1).collect();
      let combined = if frames.is_empty() { header } else { format!("{header}\n{}", frames.join("\n")) };
      let key = v8_str(scope, "stack");
      let value = v8_str(scope, &combined);
      this.define_own_property(scope, key.into(), value.into(), v8::PropertyAttribute::DONT_ENUM);
    }
  Ok(())
});

h!(dom_exception_name(scope, args, rv) {
  let name = host::this_data::<DomExceptionData, _>(scope, args, |data| data.name.clone())?;
  util::set_str(scope, rv, &name)
});

h!(dom_exception_message(scope, args, rv) {
  let message = host::this_data::<DomExceptionData, _>(scope, args, |data| data.message.clone())?;
  util::set_str(scope, rv, &message)
});

h!(dom_exception_code(scope, args, rv) {
  let code = host::this_data::<DomExceptionData, _>(scope, args, |data| exception_code(&data.name))?;
  rv.set_uint32(code as u32);
  Ok(())
});

fn own_entries() -> Vec<Entry> {
    use Kind::*;
    vec![
        (
            "DOMException",
            "constructor",
            Construct,
            dom_exception_constructor,
        ),
        ("DOMException", "name", Get, dom_exception_name),
        ("DOMException", "message", Get, dom_exception_message),
        ("DOMException", "code", Get, dom_exception_code),
    ]
}

fn table() -> &'static HashMap<(&'static str, &'static str, Kind), Handler> {
    static TABLE: OnceLock<HashMap<(&'static str, &'static str, Kind), Handler>> = OnceLock::new();
    TABLE.get_or_init(|| {
        let mut map = HashMap::new();
        let groups: Vec<Vec<Entry>> = vec![
            own_entries(),
            node::entries(),
            collections::entries(),
            events::entries(),
            window::entries(),
            document::entries(),
            location::entries(),
            navigator::entries(),
            performance::entries(),
            misc::entries(),
            css::entries(),
            network::entries(),
            html_elements::entries(),
            frames::entries(),
            mutation::entries(),
            geometry::entries(),
            media::entries(),
            worker::entries(),
            trusted_types::entries(),
            canvas::entries(),
            webgl::entries(),
            text_metrics::entries(),
            audio::entries(),
            webrtc::entries(),
            device::entries(),
        ];
        for group in groups {
            for (iface, member, kind, handler) in group {
                map.insert((iface, member, kind), handler);
            }
        }
        map
    })
}

pub fn lookup(iface: &str, member: &str, kind: Kind) -> Option<Handler> {
    if let Some(handler) = table().get(&(iface, member, kind)) {
        return Some(*handler);
    }
    let aliases: &[&str] = match iface {
        "DedicatedWorkerGlobalScope" => &["WorkerGlobalScope", "Window"],
        "WorkerGlobalScope" => &["Window"],
        "WorkerNavigator" => &["Navigator"],
        "WorkerLocation" => &["Location"],
        _ => &[],
    };
    for alias in aliases {
        if let Some(handler) = table().get(&(*alias, member, kind)) {
            return Some(*handler);
        }
    }
    if let Some(handler) = table().get(&(iface, "*", kind)) {
        return Some(*handler);
    }
    if let Some(handler) = events::generic_handler(member, kind) {
        return Some(handler);
    }
    html_elements::generic_reflect(iface, member, kind)
}

pub fn dom_exception<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    name: &str,
    message: &str,
) -> v8::Local<'s, v8::Value> {
    let realm = host::realm_of_context(scope);
    let context = host::context_of(scope, realm);
    let constructor = crate::bindings::iface_id("DOMException")
        .and_then(|iface| crate::bindings::interface_object(scope, iface));
    let _ = context;
    if let Some(constructor) = constructor {
        let message_value = v8_str(scope, message).into();
        let name_value = v8_str(scope, name).into();
        if let Some(object) = constructor.new_instance(scope, &[message_value, name_value]) {
            return object.into();
        }
    }
    let text = v8_str(scope, &format!("{name}: {message}"));
    v8::Exception::error(scope, text)
}
