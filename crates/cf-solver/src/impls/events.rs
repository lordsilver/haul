use super::util::*;
use crate::bindings::{self, Kind, Throw, v8_str};
use crate::dom::{NodeData, NodeId, ObjId, RealmId};
use crate::h;
use crate::host::{self, Backing, EventData, Listener, MouseData, dom, with};
use crate::impls::Entry;

pub fn event_data<R>(id: ObjId, f: impl FnOnce(&mut EventData) -> R) -> Option<R> {
    with(|host| match &mut host.objects[id as usize].backing {
        Backing::Event(data) => Some(f(data)),
        _ => None,
    })
}

fn this_event<'s, R>(
    scope: &mut v8::PinScope<'s, '_>,
    args: &v8::FunctionCallbackArguments<'s>,
    f: impl FnOnce(&mut EventData) -> R,
) -> Result<R, Throw> {
    let id = host::this_obj(scope, args)?;
    event_data(id, f).ok_or_else(|| Throw::Type("Illegal invocation".into()))
}

pub fn target_obj<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    value: v8::Local<'s, v8::Object>,
) -> Option<ObjId> {
    if let Some(id) = host::obj_id(scope, value) {
        return Some(id);
    }
    let count = with(|host| host.realms.len());
    for realm in 0..count {
        let context = host::context_of(scope, realm as RealmId);
        if context.global(scope) == value {
            return Some(with(|host| host.realms[realm].window));
        }
    }
    let context = value.get_creation_context(scope)?;
    let realm = host::realm_id_of(scope, context);
    let global = context.global(scope);
    if global.get_prototype(scope) == value.get_prototype(scope) {
        return Some(with(|host| host.realms[realm as usize].window));
    }
    None
}

fn listener_target<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    args: &v8::FunctionCallbackArguments<'s>,
) -> Result<ObjId, Throw> {
    target_obj(scope, args.this()).ok_or_else(|| Throw::Type("Illegal invocation".into()))
}

h!(add_event_listener(scope, args, rv) {
  let target = listener_target(scope, args)?;
  need(args, 2, "addEventListener", "EventTarget")?;
  let kind = arg_string(scope, args, 0)?;
  let callback = args.get(1);
  if callback.is_null_or_undefined() {
    return Ok(());
  }
  if !callback.is_object() {
    return Err(Throw::Type("Failed to execute 'addEventListener' on 'EventTarget': The callback provided as parameter 2 is not an object.".into()));
  }
  let options = args.get(2);
  let (capture, once, passive) = if options.is_object() {
    (dict_bool(scope, options, "capture").unwrap_or(false), dict_bool(scope, options, "once").unwrap_or(false), dict_bool(scope, options, "passive").unwrap_or(false))
  } else {
    (options.boolean_value(scope), false, false)
  };
  let exists = with(|host| host.objects[target as usize].listeners.iter().any(|listener| !listener.removed && !listener.attribute && listener.kind == kind && listener.capture == capture && v8::Local::new(scope, &listener.callback) == callback));
  if exists {
    return Ok(());
  }
  let callback = v8::Global::new(scope, callback);
  with(|host| host.objects[target as usize].listeners.push(Listener { kind, callback, capture, once, passive, removed: false, attribute: false }));
  Ok(())
});

h!(remove_event_listener(scope, args, rv) {
  let target = listener_target(scope, args)?;
  need(args, 2, "removeEventListener", "EventTarget")?;
  let kind = arg_string(scope, args, 0)?;
  let callback = args.get(1);
  let options = args.get(2);
  let capture = if options.is_object() { dict_bool(scope, options, "capture").unwrap_or(false) } else { options.boolean_value(scope) };
  let count = with(|host| host.objects[target as usize].listeners.len());
  for index in 0..count {
    let matches = with(|host| {
      let listener = &host.objects[target as usize].listeners[index];
      !listener.removed && !listener.attribute && listener.kind == kind && listener.capture == capture && v8::Local::new(scope, &listener.callback) == callback
    });
    if matches {
      with(|host| host.objects[target as usize].listeners[index].removed = true);
    }
  }
  Ok(())
});

h!(dispatch_event_method(scope, args, rv) {
  let target = listener_target(scope, args)?;
  need(args, 1, "dispatchEvent", "EventTarget")?;
  let value = args.get(0);
  let event = value.to_object(scope).filter(|_| value.is_object()).and_then(|object| host::obj_id(scope, object).filter(|id| event_data(*id, |_| ()).is_some()));
  let Some(event) = event else {
    return Err(Throw::Type("Failed to execute 'dispatchEvent' on 'EventTarget': parameter 1 is not of type 'Event'.".into()));
  };
  if event_data(event, |data| data.dispatching).unwrap_or(false) {
    return Err(Throw::Dom("InvalidStateError", "Failed to execute 'dispatchEvent' on 'EventTarget': The event is already being dispatched.".into()));
  }
  event_data(event, |data| data.trusted = false);
  let result = dispatch(scope, target, event);
  rv.set_bool(result);
  Ok(())
});

h!(event_target_constructor(scope, args, rv) {
  host::adopt_this(scope, args.this(), Backing::Plain);
  Ok(())
});

fn path_for(target: ObjId, kind: &str, composed: bool) -> Vec<ObjId> {
    let node = host::node_of_obj(target);
    let Some(node) = node else {
        return vec![target];
    };
    let mut nodes: Vec<NodeId> = vec![node];
    let mut window = None;
    dom(|dom| {
        let mut current = node;
        loop {
            let next = match &dom.node(current).data {
                NodeData::ShadowRoot { host, .. } => {
                    if composed {
                        Some(*host)
                    } else {
                        None
                    }
                }
                NodeData::Document(data) => {
                    if kind != "load" {
                        window = data.realm;
                    }
                    None
                }
                _ => dom.node(current).parent,
            };
            match next {
                Some(next) => {
                    nodes.push(next);
                    current = next;
                }
                None => break,
            }
        }
    });
    let mut path: Vec<ObjId> = nodes.into_iter().map(host::node_obj).collect();
    if let Some(realm) = window {
        path.push(with(|host| host.realms[realm as usize].window));
    }
    path
}

pub fn obj_value<'s>(scope: &mut v8::PinScope<'s, '_>, id: ObjId) -> v8::Local<'s, v8::Value> {
    if let Some(wrapper) = host::wrapper(scope, id) {
        return wrapper.into();
    }
    if let Some(node) = host::node_of_obj(id) {
        return host::wrap_node(scope, node).into();
    }
    v8::null(scope).into()
}

thread_local! {
  static CURRENT: std::cell::RefCell<Vec<(RealmId, ObjId)>> = const { std::cell::RefCell::new(Vec::new()) };
}

pub fn current_event(realm: RealmId) -> Option<ObjId> {
    CURRENT.with(|current| {
        current
            .borrow()
            .iter()
            .rev()
            .find(|(owner, _)| *owner == realm)
            .map(|(_, event)| *event)
    })
}

fn invoke<'s>(scope: &mut v8::PinScope<'s, '_>, current: ObjId, event: ObjId, phase: u16) {
    let (kind, capture_only, bubble_only) =
        event_data(event, |data| (data.kind.clone(), phase == 1, phase == 3)).unwrap();
    let count = with(|host| host.objects[current as usize].listeners.len());
    event_data(event, |data| {
        data.current_target = Some(current);
        data.phase = phase;
    });
    for index in 0..count {
        let callback = with(|host| {
            let listener = host.objects[current as usize].listeners.get(index)?;
            if listener.removed
                || listener.kind != kind
                || (capture_only && !listener.capture)
                || (bubble_only && listener.capture)
            {
                return None;
            }
            Some((
                v8::Global::clone(&listener.callback),
                listener.once,
                listener.attribute,
            ))
        });
        let Some((callback, once, attribute)) = callback else {
            continue;
        };
        if once {
            with(|host| host.objects[current as usize].listeners[index].removed = true);
        }
        if event_data(event, |data| data.stop_immediate).unwrap_or(false) {
            break;
        }
        let callback = v8::Local::new(scope, &callback);
        let this = obj_value(scope, current);
        let event_value = obj_value(scope, event);
        if callback.is_function() {
            let is_window_error = attribute
                && kind == "error"
                && with(|host| {
                    matches!(host.objects[current as usize].backing, Backing::Window(_))
                });
            let result = if is_window_error {
                let error_args = crate::impls::window::error_handler_args(scope, event);
                call_function(scope, callback, this, &error_args, "listener")
            } else {
                call_function(scope, callback, this, &[event_value], "listener")
            };
            if attribute && let Some(result) = result {
                let cancel = if kind == "error" {
                    result.is_true()
                } else {
                    result.is_false()
                };
                if cancel {
                    event_data(event, |data| {
                        if data.cancelable {
                            data.default_prevented = true;
                        }
                    });
                }
            }
        } else if let Some(object) = callback.to_object(scope)
            && let Some(handle) = get_prop(scope, object, "handleEvent")
        {
            if handle.is_function() {
                call_function(scope, handle, callback, &[event_value], "listener");
            } else {
                let message = bindings::v8_str(scope, "The provided callback is not a function.");
                let error = v8::Exception::type_error(scope, message);
                host::report_exception(scope, error, "listener");
            }
        }
    }
}

pub fn dispatch<'s>(scope: &mut v8::PinScope<'s, '_>, target: ObjId, event: ObjId) -> bool {
    let (kind, bubbles, composed) = event_data(event, |data| {
        data.dispatching = true;
        data.target = Some(target);
        data.stop = false;
        data.stop_immediate = false;
        (data.kind.clone(), data.bubbles, data.composed)
    })
    .unwrap();
    let path = path_for(target, &kind, composed);
    let realm = with(|host| host.objects[target as usize].realm);
    CURRENT.with(|current| current.borrow_mut().push((realm, event)));
    for &current in path.iter().skip(1).rev() {
        if event_data(event, |data| data.stop).unwrap_or(false) {
            break;
        }
        invoke(scope, current, event, 1);
    }
    if !event_data(event, |data| data.stop).unwrap_or(false) {
        invoke(scope, target, event, 2);
    }
    if bubbles {
        for &current in path.iter().skip(1) {
            if event_data(event, |data| data.stop).unwrap_or(false) {
                break;
            }
            invoke(scope, current, event, 3);
        }
    }
    CURRENT.with(|current| current.borrow_mut().pop());
    event_data(event, |data| {
        data.dispatching = false;
        data.phase = 0;
        data.current_target = None;
        data.stop = false;
        data.stop_immediate = false;
        !data.default_prevented
    })
    .unwrap_or(true)
}

pub fn create_event<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    realm: RealmId,
    iface: &str,
    data: EventData,
) -> (ObjId, v8::Local<'s, v8::Object>) {
    let id = host::add_object(Backing::Event(Box::new(data)), realm);
    let object = host::create_wrapper(scope, id, iface);
    (id, object)
}

pub fn fire<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    target: ObjId,
    kind: &str,
    bubbles: bool,
    cancelable: bool,
) -> bool {
    let realm = with(|host| host.objects[target as usize].realm);
    let stamp = crate::impls::performance::now(realm);
    let (event, _) = create_event(
        scope,
        realm,
        "Event",
        EventData::new(kind, bubbles, cancelable, true, stamp),
    );
    dispatch(scope, target, event)
}

fn handler_listener_index(target: ObjId, kind: &str) -> Option<usize> {
    with(|host| {
        host.objects[target as usize]
            .listeners
            .iter()
            .position(|listener| listener.attribute && listener.kind == kind)
    })
}

h!(get_event_handler(scope, args, rv) {
  let target = listener_target(scope, args)?;
  let name = member_name(args);
  let kind = name.trim_start_matches("on").to_string();
  match handler_listener_index(target, &kind) {
    Some(index) => {
      let value = with(|host| v8::Global::clone(&host.objects[target as usize].listeners[index].callback));
      let local = v8::Local::new(scope, &value);
      if local.is_function() {
        rv.set(local);
      } else {
        rv.set_null();
      }
    }
    None => rv.set_null(),
  }
  Ok(())
});

h!(set_event_handler(scope, args, rv) {
  let target = listener_target(scope, args)?;
  let name = member_name(args);
  let kind = name.trim_start_matches("on").to_string();
  let value = args.get(0);
  let callback = if value.is_function() || (value.is_object() && !value.is_null()) { v8::Global::new(scope, value) } else { v8::Global::new(scope, v8::Local::<v8::Value>::from(v8::null(scope))) };
  match handler_listener_index(target, &kind) {
    Some(index) => with(|host| host.objects[target as usize].listeners[index].callback = callback),
    None => with(|host| host.objects[target as usize].listeners.push(Listener { kind, callback, capture: false, once: false, passive: false, removed: false, attribute: true })),
  }
  Ok(())
});

h!(event_type(scope, args, rv) {
  let kind = this_event(scope, args, |data| data.kind.clone())?;
  set_str(scope, rv, &kind)
});

h!(event_target(scope, args, rv) {
  let target = this_event(scope, args, |data| data.target)?;
  match target {
    Some(target) => rv.set(obj_value(scope, target)),
    None => rv.set_null(),
  }
  Ok(())
});

h!(event_current_target(scope, args, rv) {
  let target = this_event(scope, args, |data| data.current_target)?;
  match target {
    Some(target) => rv.set(obj_value(scope, target)),
    None => rv.set_null(),
  }
  Ok(())
});

h!(event_phase(scope, args, rv) {
  rv.set_uint32(this_event(scope, args, |data| data.phase)? as u32);
  Ok(())
});

h!(event_bubbles(scope, args, rv) {
  rv.set_bool(this_event(scope, args, |data| data.bubbles)?);
  Ok(())
});

h!(event_cancelable(scope, args, rv) {
  rv.set_bool(this_event(scope, args, |data| data.cancelable)?);
  Ok(())
});

h!(event_composed(scope, args, rv) {
  rv.set_bool(this_event(scope, args, |data| data.composed)?);
  Ok(())
});

h!(event_default_prevented(scope, args, rv) {
  rv.set_bool(this_event(scope, args, |data| data.default_prevented)?);
  Ok(())
});

h!(event_return_value(scope, args, rv) {
  rv.set_bool(!this_event(scope, args, |data| data.default_prevented)?);
  Ok(())
});

h!(event_set_return_value(scope, args, rv) {
  let value = arg_bool(scope, args, 0);
  this_event(scope, args, |data| {
    if !value && data.cancelable {
      data.default_prevented = true;
    }
  })?;
  Ok(())
});

h!(event_is_trusted(scope, args, rv) {
  rv.set_bool(this_event(scope, args, |data| data.trusted)?);
  Ok(())
});

h!(event_time_stamp(scope, args, rv) {
  rv.set_double(this_event(scope, args, |data| data.time_stamp)?);
  Ok(())
});

h!(event_cancel_bubble(scope, args, rv) {
  rv.set_bool(this_event(scope, args, |data| data.stop)?);
  Ok(())
});

h!(event_set_cancel_bubble(scope, args, rv) {
  let value = arg_bool(scope, args, 0);
  this_event(scope, args, |data| {
    if value {
      data.stop = true;
    }
  })?;
  Ok(())
});

h!(event_stop_propagation(scope, args, rv) {
  this_event(scope, args, |data| data.stop = true)?;
  Ok(())
});

h!(event_stop_immediate(scope, args, rv) {
  this_event(scope, args, |data| {
    data.stop = true;
    data.stop_immediate = true;
  })?;
  Ok(())
});

h!(event_prevent_default(scope, args, rv) {
  this_event(scope, args, |data| {
    if data.cancelable {
      data.default_prevented = true;
    }
  })?;
  Ok(())
});

h!(event_composed_path(scope, args, rv) {
  let (target, kind, composed, dispatching) = this_event(scope, args, |data| (data.target, data.kind.clone(), data.composed, data.dispatching))?;
  let path = match target {
    Some(target) if dispatching => path_for(target, &kind, composed),
    _ => Vec::new(),
  };
  let values: Vec<v8::Local<v8::Value>> = path.into_iter().map(|id| obj_value(scope, id)).collect();
  rv.set(v8::Array::new_with_elements(scope, &values).into());
  Ok(())
});

h!(event_init(scope, args, rv) {
  let kind = arg_string(scope, args, 0)?;
  let bubbles = arg_bool(scope, args, 1);
  let cancelable = arg_bool(scope, args, 2);
  this_event(scope, args, |data| {
    if !data.dispatching {
      data.kind = kind;
      data.bubbles = bubbles;
      data.cancelable = cancelable;
      data.default_prevented = false;
      data.initialized = true;
    }
  })?;
  Ok(())
});

fn interface_of_call(args: &v8::FunctionCallbackArguments) -> &'static str {
    let iface = v8::Local::<v8::Integer>::try_from(args.data())
        .map(|data| data.value() as usize)
        .unwrap_or(0);
    bindings::iface_name(iface)
}

h!(event_constructor(scope, args, rv) {
  let iface = interface_of_call(args);
  need(args, 1, "", iface).map_err(|_| Throw::Type(format!("Failed to construct '{iface}': 1 argument required, but only 0 present.")))?;
  let kind = arg_string(scope, args, 0)?;
  let init = args.get(1);
  let realm = host::realm_of_context(scope);
  let stamp = crate::impls::performance::now(realm);
  let mut data = EventData::new(&kind, dict_bool(scope, init, "bubbles").unwrap_or(false), dict_bool(scope, init, "cancelable").unwrap_or(false), false, stamp);
  data.composed = dict_bool(scope, init, "composed").unwrap_or(false);
  if matches!(iface, "MouseEvent" | "PointerEvent" | "WheelEvent" | "DragEvent") {
    let mut mouse = MouseData {
      screen_x: dict_f64(scope, init, "screenX").unwrap_or(0.0),
      screen_y: dict_f64(scope, init, "screenY").unwrap_or(0.0),
      client_x: dict_f64(scope, init, "clientX").unwrap_or(0.0),
      client_y: dict_f64(scope, init, "clientY").unwrap_or(0.0),
      button: dict_f64(scope, init, "button").unwrap_or(0.0) as i16,
      buttons: dict_f64(scope, init, "buttons").unwrap_or(0.0) as u16,
      detail: dict_f64(scope, init, "detail").unwrap_or(0.0) as i32,
      ..Default::default()
    };
    if iface == "PointerEvent" {
      mouse.pointer_id = dict_f64(scope, init, "pointerId").unwrap_or(0.0) as i32;
      mouse.pointer_type = dict_string(scope, init, "pointerType").unwrap_or_default();
      mouse.width = dict_f64(scope, init, "width").unwrap_or(1.0);
      mouse.height = dict_f64(scope, init, "height").unwrap_or(1.0);
      mouse.pressure = dict_f64(scope, init, "pressure").unwrap_or(0.0);
      mouse.is_primary = dict_bool(scope, init, "isPrimary").unwrap_or(false);
    }
    data.mouse = Some(mouse);
  }
  for name in ["data", "detail", "error", "message", "filename", "lineno", "colno", "lengthComputable", "loaded", "total", "key", "code", "state", "reason", "promise", "relatedTarget", "source", "ports"] {
    if let Some(value) = dict_value(scope, init, name) {
      if name == "data" {
        data.data = Some(v8::Global::new(scope, value));
      } else if name == "source" {
        data.source = Some(v8::Global::new(scope, value));
      } else {
        data.extra.insert(name.to_string(), v8::Global::new(scope, value));
      }
    }
  }
  if let Some(origin) = dict_string(scope, init, "origin") {
    data.origin = origin;
  }
  host::adopt_this(scope, args.this(), Backing::Event(Box::new(data)));
  Ok(())
});

fn extra<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    args: &v8::FunctionCallbackArguments<'s>,
    name: &str,
) -> Result<Option<v8::Local<'s, v8::Value>>, Throw> {
    let global = this_event(scope, args, |data| data.extra.get(name).cloned())?;
    Ok(global.map(|global| v8::Local::new(scope, &global)))
}

macro_rules! extra_getter {
  ($name:ident, $key:expr, $default:expr) => {
    h!($name(scope, args, rv) {
      match extra(scope, args, $key)? {
        Some(value) => rv.set(value),
        None => {
          let fallback: fn(&mut v8::PinScope<'s, 'i>, &mut v8::ReturnValue<'s, v8::Value>) = $default;
          fallback(scope, rv)
        }
      }
      Ok(())
    });
  };
}

extra_getter!(detail_getter, "detail", |_scope, rv| rv.set_null());
extra_getter!(error_getter, "error", |_scope, rv| rv.set_null());
extra_getter!(message_getter, "message", |scope, rv| rv
    .set(v8_str(scope, "").into()));
extra_getter!(filename_getter, "filename", |scope, rv| rv
    .set(v8_str(scope, "").into()));
extra_getter!(lineno_getter, "lineno", |_scope, rv| rv.set_int32(0));
extra_getter!(colno_getter, "colno", |_scope, rv| rv.set_int32(0));
extra_getter!(
    length_computable_getter,
    "lengthComputable",
    |_scope, rv| rv.set_bool(false)
);
extra_getter!(loaded_getter, "loaded", |_scope, rv| rv.set_int32(0));
extra_getter!(total_getter, "total", |_scope, rv| rv.set_int32(0));
extra_getter!(key_getter, "key", |scope, rv| rv
    .set(v8_str(scope, "").into()));
extra_getter!(code_getter, "code", |scope, rv| rv
    .set(v8_str(scope, "").into()));
extra_getter!(state_getter, "state", |_scope, rv| rv.set_null());
extra_getter!(reason_getter, "reason", |_scope, rv| rv.set_undefined());
extra_getter!(promise_getter, "promise", |_scope, rv| rv.set_undefined());
extra_getter!(ui_detail_getter, "detail", |_scope, rv| rv.set_int32(0));

h!(message_data(scope, args, rv) {
  let data = this_event(scope, args, |data| data.data.clone())?;
  match data {
    Some(global) => rv.set(v8::Local::new(scope, &global)),
    None => rv.set_null(),
  }
  Ok(())
});

h!(message_origin(scope, args, rv) {
  let origin = this_event(scope, args, |data| data.origin.clone())?;
  set_str(scope, rv, &origin)
});

h!(message_source(scope, args, rv) {
  let source = this_event(scope, args, |data| data.source.clone())?;
  match source {
    Some(global) => rv.set(v8::Local::new(scope, &global)),
    None => rv.set_null(),
  }
  Ok(())
});

h!(message_last_event_id(scope, args, rv) {
  set_str(scope, rv, "")
});

h!(message_ports(scope, args, rv) {
  let array = v8::Array::new(scope, 0);
  array.set_integrity_level(scope, v8::IntegrityLevel::Frozen);
  rv.set(array.into());
  Ok(())
});

h!(ui_view(scope, args, rv) {
  let realm = host::realm_of_context(scope);
  let trusted = this_event(scope, args, |data| data.trusted && data.mouse.is_some())?;
  if trusted {
    let context = host::context_of(scope, realm);
    rv.set(context.global(scope).into());
  } else {
    rv.set_null();
  }
  Ok(())
});

h!(ui_which(scope, args, rv) {
  let button = this_event(scope, args, |data| data.mouse.as_ref().map(|mouse| mouse.button))?;
  rv.set_int32(button.map(|button| button as i32 + 1).unwrap_or(0));
  Ok(())
});

fn mouse<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    args: &v8::FunctionCallbackArguments<'s>,
) -> Result<MouseData, Throw> {
    Ok(this_event(scope, args, |data| data.mouse.clone())?.unwrap_or_default())
}

macro_rules! mouse_getter {
  ($name:ident, |$mouse:ident| $value:expr) => {
    h!($name(scope, args, rv) {
      let $mouse = mouse(scope, args)?;
      rv.set_double($value as f64);
      Ok(())
    });
  };
}

mouse_getter!(screen_x, |m| m.screen_x);
mouse_getter!(screen_y, |m| m.screen_y);
mouse_getter!(client_x, |m| m.client_x);
mouse_getter!(client_y, |m| m.client_y);
mouse_getter!(button, |m| m.button);
mouse_getter!(buttons, |m| m.buttons);
mouse_getter!(movement_x, |m| m.movement_x);
mouse_getter!(movement_y, |m| m.movement_y);
mouse_getter!(pointer_id, |m| m.pointer_id);
mouse_getter!(pointer_width, |m| m.width);
mouse_getter!(pointer_height, |m| m.height);
mouse_getter!(pressure, |m| m.pressure);
mouse_getter!(zero, |m| 0);

h!(offset_x(scope, args, rv) {
  let (mouse, target) = this_event(scope, args, |data| (data.mouse.clone().unwrap_or_default(), data.target))?;
  if let Some((x, _)) = mouse.offset {
    rv.set_double(x);
    return Ok(());
  }
  let left = target.and_then(host::node_of_obj).map(|node| crate::impls::layout::rect_of(node).0).unwrap_or(0.0);
  rv.set_double((mouse.client_x - left).round());
  Ok(())
});

h!(offset_y(scope, args, rv) {
  let (mouse, target) = this_event(scope, args, |data| (data.mouse.clone().unwrap_or_default(), data.target))?;
  if let Some((_, y)) = mouse.offset {
    rv.set_double(y);
    return Ok(());
  }
  let top = target.and_then(host::node_of_obj).map(|node| crate::impls::layout::rect_of(node).1).unwrap_or(0.0);
  rv.set_double((mouse.client_y - top).round());
  Ok(())
});

h!(layer_x(scope, args, rv) {
  let mouse = mouse(scope, args)?;
  rv.set_double(mouse.layer.map(|layer| layer.0).unwrap_or(mouse.client_x));
  Ok(())
});

h!(layer_y(scope, args, rv) {
  let mouse = mouse(scope, args)?;
  rv.set_double(mouse.layer.map(|layer| layer.1).unwrap_or(mouse.client_y));
  Ok(())
});

h!(pointer_type(scope, args, rv) {
  let mouse = mouse(scope, args)?;
  set_str(scope, rv, &mouse.pointer_type)
});

h!(is_primary(scope, args, rv) {
  let mouse = mouse(scope, args)?;
  rv.set_bool(mouse.is_primary);
  Ok(())
});

h!(false_getter(scope, args, rv) {
  rv.set_bool(false);
  Ok(())
});

h!(related_target(scope, args, rv) {
  let related = this_event(scope, args, |data| data.related_target)?;
  match related {
    Some(id) => rv.set(obj_value(scope, id)),
    None => rv.set_null(),
  }
  Ok(())
});

h!(empty_array(scope, args, rv) {
  rv.set(v8::Array::new(scope, 0).into());
  Ok(())
});

h!(get_modifier_state(scope, args, rv) {
  rv.set_bool(false);
  Ok(())
});

h!(pi_half(scope, args, rv) {
  rv.set_double(std::f64::consts::FRAC_PI_2);
  Ok(())
});

pub fn entries() -> Vec<Entry> {
    use Kind::*;
    let mut out: Vec<Entry> = vec![
        (
            "EventTarget",
            "addEventListener",
            Method,
            add_event_listener,
        ),
        (
            "EventTarget",
            "removeEventListener",
            Method,
            remove_event_listener,
        ),
        (
            "EventTarget",
            "dispatchEvent",
            Method,
            dispatch_event_method,
        ),
        (
            "EventTarget",
            "constructor",
            Construct,
            event_target_constructor,
        ),
        ("Event", "type", Get, event_type),
        ("Event", "target", Get, event_target),
        ("Event", "srcElement", Get, event_target),
        ("Event", "currentTarget", Get, event_current_target),
        ("Event", "eventPhase", Get, event_phase),
        ("Event", "bubbles", Get, event_bubbles),
        ("Event", "cancelable", Get, event_cancelable),
        ("Event", "composed", Get, event_composed),
        ("Event", "defaultPrevented", Get, event_default_prevented),
        ("Event", "returnValue", Get, event_return_value),
        ("Event", "returnValue", Set, event_set_return_value),
        ("Event", "isTrusted", Get, event_is_trusted),
        ("Event", "timeStamp", Get, event_time_stamp),
        ("Event", "cancelBubble", Get, event_cancel_bubble),
        ("Event", "cancelBubble", Set, event_set_cancel_bubble),
        ("Event", "stopPropagation", Method, event_stop_propagation),
        (
            "Event",
            "stopImmediatePropagation",
            Method,
            event_stop_immediate,
        ),
        ("Event", "preventDefault", Method, event_prevent_default),
        ("Event", "composedPath", Method, event_composed_path),
        ("Event", "initEvent", Method, event_init),
        ("CustomEvent", "detail", Get, detail_getter),
        ("ErrorEvent", "error", Get, error_getter),
        ("ErrorEvent", "message", Get, message_getter),
        ("ErrorEvent", "filename", Get, filename_getter),
        ("ErrorEvent", "lineno", Get, lineno_getter),
        ("ErrorEvent", "colno", Get, colno_getter),
        (
            "ProgressEvent",
            "lengthComputable",
            Get,
            length_computable_getter,
        ),
        ("ProgressEvent", "loaded", Get, loaded_getter),
        ("ProgressEvent", "total", Get, total_getter),
        ("KeyboardEvent", "key", Get, key_getter),
        ("KeyboardEvent", "code", Get, code_getter),
        ("PopStateEvent", "state", Get, state_getter),
        ("PromiseRejectionEvent", "reason", Get, reason_getter),
        ("PromiseRejectionEvent", "promise", Get, promise_getter),
        ("MessageEvent", "data", Get, message_data),
        ("MessageEvent", "origin", Get, message_origin),
        ("MessageEvent", "source", Get, message_source),
        ("MessageEvent", "lastEventId", Get, message_last_event_id),
        ("MessageEvent", "ports", Get, message_ports),
        ("UIEvent", "view", Get, ui_view),
        ("UIEvent", "detail", Get, ui_detail_getter),
        ("UIEvent", "which", Get, ui_which),
        ("MouseEvent", "screenX", Get, screen_x),
        ("MouseEvent", "screenY", Get, screen_y),
        ("MouseEvent", "clientX", Get, client_x),
        ("MouseEvent", "clientY", Get, client_y),
        ("MouseEvent", "pageX", Get, client_x),
        ("MouseEvent", "pageY", Get, client_y),
        ("MouseEvent", "x", Get, client_x),
        ("MouseEvent", "y", Get, client_y),
        ("MouseEvent", "offsetX", Get, offset_x),
        ("MouseEvent", "offsetY", Get, offset_y),
        ("MouseEvent", "layerX", Get, layer_x),
        ("MouseEvent", "layerY", Get, layer_y),
        ("MouseEvent", "button", Get, button),
        ("MouseEvent", "buttons", Get, buttons),
        ("MouseEvent", "movementX", Get, movement_x),
        ("MouseEvent", "movementY", Get, movement_y),
        ("MouseEvent", "ctrlKey", Get, false_getter),
        ("MouseEvent", "shiftKey", Get, false_getter),
        ("MouseEvent", "altKey", Get, false_getter),
        ("MouseEvent", "metaKey", Get, false_getter),
        ("MouseEvent", "relatedTarget", Get, related_target),
        ("MouseEvent", "getModifierState", Method, get_modifier_state),
        ("PointerEvent", "pointerId", Get, pointer_id),
        ("PointerEvent", "width", Get, pointer_width),
        ("PointerEvent", "height", Get, pointer_height),
        ("PointerEvent", "pressure", Get, pressure),
        ("PointerEvent", "tangentialPressure", Get, zero),
        ("PointerEvent", "tiltX", Get, zero),
        ("PointerEvent", "tiltY", Get, zero),
        ("PointerEvent", "twist", Get, zero),
        ("PointerEvent", "altitudeAngle", Get, pi_half),
        ("PointerEvent", "azimuthAngle", Get, zero),
        ("PointerEvent", "pointerType", Get, pointer_type),
        ("PointerEvent", "isPrimary", Get, is_primary),
        ("PointerEvent", "persistentDeviceId", Get, zero),
        ("PointerEvent", "getCoalescedEvents", Method, empty_array),
        ("PointerEvent", "getPredictedEvents", Method, empty_array),
    ];
    for iface in [
        "Event",
        "CustomEvent",
        "MessageEvent",
        "MouseEvent",
        "PointerEvent",
        "UIEvent",
        "ProgressEvent",
        "ErrorEvent",
        "KeyboardEvent",
        "FocusEvent",
        "WheelEvent",
        "PopStateEvent",
        "HashChangeEvent",
        "PageTransitionEvent",
        "PromiseRejectionEvent",
        "InputEvent",
        "CompositionEvent",
        "TouchEvent",
        "DragEvent",
        "AnimationEvent",
        "TransitionEvent",
        "StorageEvent",
        "CloseEvent",
        "SubmitEvent",
        "ToggleEvent",
        "BeforeUnloadEvent",
    ] {
        out.push((iface, "constructor", Construct, event_constructor));
    }
    out
}

pub fn generic_handler(member: &str, kind: Kind) -> Option<crate::bindings::Handler> {
    if !member.starts_with("on") {
        return None;
    }
    match kind {
        Kind::Get => Some(get_event_handler),
        Kind::Set => Some(set_event_handler),
        _ => None,
    }
}
