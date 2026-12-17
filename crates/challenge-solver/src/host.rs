use crate::bindings::{self, Throw};
use crate::dom::{Dom, NodeData, NodeId, ObjId, RealmId};
use std::any::Any;
use std::cell::RefCell;
use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap, VecDeque};
use std::time::{Duration, Instant};

pub type TaskFn = Box<dyn for<'s, 'i> FnOnce(&mut v8::PinScope<'s, 'i>)>;

pub enum Backing {
    Node(NodeId),
    Window(RealmId),
    Event(Box<EventData>),
    Plain,
    Data(Box<dyn Any>),
}

#[allow(dead_code)]
pub struct Listener {
    pub kind: String,
    pub callback: v8::Global<v8::Value>,
    pub capture: bool,
    pub once: bool,
    pub passive: bool,
    pub removed: bool,
    pub attribute: bool,
}

pub struct Obj {
    pub backing: Backing,
    pub wrapper: Option<v8::Global<v8::Object>>,
    pub realm: RealmId,
    pub listeners: Vec<Listener>,
}

#[allow(dead_code)]
#[derive(Default, Clone)]
pub struct MouseData {
    pub screen_x: f64,
    pub screen_y: f64,
    pub client_x: f64,
    pub client_y: f64,
    pub button: i16,
    pub buttons: u16,
    pub detail: i32,
    pub pointer_id: i32,
    pub pointer_type: String,
    pub width: f64,
    pub height: f64,
    pub pressure: f64,
    pub is_primary: bool,
    pub movement_x: f64,
    pub movement_y: f64,
    pub offset: Option<(f64, f64)>,
    pub layer: Option<(f64, f64)>,
}

pub struct EventData {
    pub kind: String,
    pub bubbles: bool,
    pub cancelable: bool,
    pub composed: bool,
    pub trusted: bool,
    pub default_prevented: bool,
    pub stop: bool,
    pub stop_immediate: bool,
    pub dispatching: bool,
    pub initialized: bool,
    pub phase: u16,
    pub target: Option<ObjId>,
    pub current_target: Option<ObjId>,
    pub related_target: Option<ObjId>,
    pub time_stamp: f64,
    pub mouse: Option<MouseData>,
    pub data: Option<v8::Global<v8::Value>>,
    pub origin: String,
    pub source: Option<v8::Global<v8::Value>>,
    pub extra: HashMap<String, v8::Global<v8::Value>>,
}

impl EventData {
    pub fn new(
        kind: &str,
        bubbles: bool,
        cancelable: bool,
        trusted: bool,
        time_stamp: f64,
    ) -> Self {
        EventData {
            kind: kind.to_string(),
            bubbles,
            cancelable,
            composed: false,
            trusted,
            default_prevented: false,
            stop: false,
            stop_immediate: false,
            dispatching: false,
            initialized: true,
            phase: 0,
            target: None,
            current_target: None,
            related_target: None,
            time_stamp,
            mouse: None,
            data: None,
            origin: String::new(),
            source: None,
            extra: HashMap::new(),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum RealmKind {
    Page,
    Frame,
    Blank,
    Worker,
}

#[allow(dead_code)]
pub struct Realm {
    pub context: v8::Global<v8::Context>,
    pub doc: NodeId,
    pub window: ObjId,
    pub kind: RealmKind,
    pub url: String,
    pub origin: String,
    pub parent: Option<RealmId>,
    pub frame_element: Option<NodeId>,
    pub cross_origin_parent: bool,
    pub time_origin: f64,
    pub started: Instant,
    pub nav_start: f64,
    pub singletons: HashMap<&'static str, ObjId>,
    pub name: String,
    pub closed: bool,
    pub label: &'static str,
    pub storage: HashMap<&'static str, Vec<(String, String)>>,
    pub cookies: Vec<(String, String)>,
    pub referrer: String,
}

pub struct Timer {
    pub realm: RealmId,
    pub callback: v8::Global<v8::Value>,
    pub args: Vec<v8::Global<v8::Value>>,
    pub interval: Option<Duration>,
    pub nesting: u32,
}

pub struct Host {
    pub dom: Dom,
    pub objects: Vec<Obj>,
    pub realms: Vec<Realm>,
    pub tasks: VecDeque<(RealmId, TaskFn)>,
    pub timers: HashMap<u32, Timer>,
    pub timer_queue: BinaryHeap<Reverse<(Instant, u64, u32)>>,
    pub next_timer: u32,
    pub timer_seq: u64,
    pub current_nesting: u32,
    pub errors: Vec<String>,
    pub started: Instant,
    pub epoch_ms: f64,
    pub pending_network: usize,
    pub log: bool,
    pub misc: HashMap<&'static str, Box<dyn Any>>,
}

thread_local! {
  pub static HOST: RefCell<Host> = RefCell::new(Host::new());
}

pub fn now_epoch_ms() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs_f64() * 1000.0)
        .unwrap_or(0.0)
}

impl Host {
    fn new() -> Self {
        let mut dom = Dom::default();
        dom.create_document(None, "about:blank", true);
        Host {
            dom,
            objects: Vec::new(),
            realms: Vec::new(),
            tasks: VecDeque::new(),
            timers: HashMap::new(),
            timer_queue: BinaryHeap::new(),
            next_timer: 1,
            timer_seq: 0,
            current_nesting: 0,
            errors: Vec::new(),
            started: Instant::now(),
            epoch_ms: now_epoch_ms(),
            pending_network: 0,
            log: std::env::var("CF_LOG").is_ok(),
            misc: HashMap::new(),
        }
    }
}

pub fn with<R>(f: impl FnOnce(&mut Host) -> R) -> R {
    HOST.with(|host| f(&mut host.borrow_mut()))
}

pub fn dom<R>(f: impl FnOnce(&Dom) -> R) -> R {
    HOST.with(|host| f(&host.borrow().dom))
}

pub fn dom_mut<R>(f: impl FnOnce(&mut Dom) -> R) -> R {
    HOST.with(|host| f(&mut host.borrow_mut().dom))
}

pub fn log(message: impl AsRef<str>) {
    if with(|host| host.log) {
        let elapsed = with(|host| host.started.elapsed().as_secs_f64() * 1000.0);
        eprintln!("{elapsed:8.1} {}", message.as_ref());
    }
}

pub fn realm_of_context<'s>(scope: &mut v8::PinScope<'s, '_>) -> RealmId {
    let context = scope.get_current_context();
    realm_id_of(scope, context)
}

pub fn realm_id_of<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    context: v8::Local<'s, v8::Context>,
) -> RealmId {
    let count = with(|host| host.realms.len());
    for index in 0..count {
        let same = with(|host| v8::Local::new(scope, &host.realms[index].context)) == context;
        if same {
            return index as RealmId;
        }
    }
    0
}

pub fn context_of<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    realm: RealmId,
) -> v8::Local<'s, v8::Context> {
    with(|host| v8::Local::new(scope, &host.realms[realm as usize].context))
}

pub fn add_object(backing: Backing, realm: RealmId) -> ObjId {
    with(|host| {
        host.objects.push(Obj {
            backing,
            wrapper: None,
            realm,
            listeners: Vec::new(),
        });
        (host.objects.len() - 1) as ObjId
    })
}

pub fn obj_id<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    object: v8::Local<'s, v8::Object>,
) -> Option<ObjId> {
    if object.internal_field_count() == 0 {
        return None;
    }
    let field = object.get_internal_field(scope, 0)?;
    let value: v8::Local<v8::Value> = field.try_into().ok()?;
    let integer = v8::Local::<v8::Integer>::try_from(value).ok()?;
    Some(integer.value() as ObjId)
}

pub fn this_obj<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    args: &v8::FunctionCallbackArguments<'s>,
) -> Result<ObjId, Throw> {
    obj_id(scope, args.this()).ok_or_else(|| Throw::Type("Illegal invocation".into()))
}

pub fn node_of_obj(id: ObjId) -> Option<NodeId> {
    with(|host| match host.objects[id as usize].backing {
        Backing::Node(node) => Some(node),
        _ => None,
    })
}

pub fn this_node<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    args: &v8::FunctionCallbackArguments<'s>,
) -> Result<NodeId, Throw> {
    let id = this_obj(scope, args)?;
    node_of_obj(id).ok_or_else(|| Throw::Type("Illegal invocation".into()))
}

pub fn value_node<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    value: v8::Local<'s, v8::Value>,
) -> Option<NodeId> {
    let object = value.to_object(scope).filter(|_| value.is_object())?;
    node_of_obj(obj_id(scope, object)?)
}

pub fn wrapper<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    id: ObjId,
) -> Option<v8::Local<'s, v8::Object>> {
    with(|host| {
        host.objects[id as usize]
            .wrapper
            .as_ref()
            .map(|global| v8::Local::new(scope, global))
    })
}

pub fn create_wrapper<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    id: ObjId,
    iface: &str,
) -> v8::Local<'s, v8::Object> {
    if let Some(existing) = wrapper(scope, id) {
        return existing;
    }
    let realm = with(|host| host.objects[id as usize].realm);
    let worker = with(|host| {
        host.realms
            .get(realm as usize)
            .map(|realm| realm.kind == RealmKind::Worker)
            .unwrap_or(false)
    });
    let context = context_of(scope, realm);
    let object = {
        let scope = &mut v8::ContextScope::new(scope, context);
        let instance = match bindings::iface_id_in(iface, worker) {
            Some(iface_id) => {
                let template = bindings::template(scope, iface_id);
                let _ = bindings::interface_object(scope, iface_id);
                template
                    .instance_template(scope)
                    .new_instance(scope)
                    .expect("instance")
            }
            None => {
                let template = v8::ObjectTemplate::new(scope);
                template.set_internal_field_count(1);
                let instance = template.new_instance(scope).expect("instance");
                let tag_key = v8::Symbol::get_to_string_tag(scope);
                let tag = bindings::v8_str(scope, iface);
                instance.define_own_property(
                    scope,
                    tag_key.into(),
                    tag.into(),
                    v8::PropertyAttribute::DONT_ENUM | v8::PropertyAttribute::READ_ONLY,
                );
                instance
            }
        };
        let field = v8::Integer::new(scope, id as i32);
        instance.set_internal_field(0, field.into());
        instance
    };
    let global = v8::Global::new(scope, object);
    with(|host| host.objects[id as usize].wrapper = Some(global));
    object
}

pub fn wrap_new<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    backing: Backing,
    realm: RealmId,
    iface: &str,
) -> v8::Local<'s, v8::Object> {
    let id = add_object(backing, realm);
    create_wrapper(scope, id, iface)
}

pub fn adopt_this<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    object: v8::Local<'s, v8::Object>,
    backing: Backing,
) -> ObjId {
    let realm = realm_of_context(scope);
    let id = add_object(backing, realm);
    let field = v8::Integer::new(scope, id as i32);
    object.set_internal_field(0, field.into());
    let global = v8::Global::new(scope, object);
    with(|host| host.objects[id as usize].wrapper = Some(global));
    id
}

pub fn node_obj(node: NodeId) -> ObjId {
    if let Some(id) = with(|host| host.dom.node(node).obj) {
        return id;
    }
    let realm = with(|host| {
        let doc = host.dom.node(node).doc;
        match &host.dom.node(doc).data {
            NodeData::Document(data) => data.realm.unwrap_or(0),
            _ => 0,
        }
    });
    let id = add_object(Backing::Node(node), realm);
    with(|host| host.dom.node_mut(node).obj = Some(id));
    id
}

pub fn wrap_node<'s>(scope: &mut v8::PinScope<'s, '_>, node: NodeId) -> v8::Local<'s, v8::Object> {
    let id = node_obj(node);
    if let Some(existing) = wrapper(scope, id) {
        return existing;
    }
    let iface = with(|host| crate::impls::node::interface_for(&host.dom, node));
    create_wrapper(scope, id, iface)
}

pub fn node_value<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    node: Option<NodeId>,
) -> v8::Local<'s, v8::Value> {
    match node {
        Some(node) => wrap_node(scope, node).into(),
        None => v8::null(scope).into(),
    }
}

pub fn data_ref<T: 'static, R>(id: ObjId, f: impl FnOnce(&T) -> R) -> Option<R> {
    with(|host| match &host.objects[id as usize].backing {
        Backing::Data(data) => data.downcast_ref::<T>().map(f),
        _ => None,
    })
}

pub fn data_mut<T: 'static, R>(id: ObjId, f: impl FnOnce(&mut T) -> R) -> Option<R> {
    with(|host| match &mut host.objects[id as usize].backing {
        Backing::Data(data) => data.downcast_mut::<T>().map(f),
        _ => None,
    })
}

pub fn this_data<'s, T: 'static, R>(
    scope: &mut v8::PinScope<'s, '_>,
    args: &v8::FunctionCallbackArguments<'s>,
    f: impl FnOnce(&mut T) -> R,
) -> Result<R, Throw> {
    let id = this_obj(scope, args)?;
    data_mut(id, f).ok_or_else(|| Throw::Type("Illegal invocation".into()))
}

pub fn host_now() -> f64 {
    with(|host| host.started.elapsed().as_secs_f64() * 1000.0)
}

pub fn realm_now(realm: RealmId) -> f64 {
    with(|host| {
        host.started.elapsed().as_secs_f64() * 1000.0 - host.realms[realm as usize].nav_start
    })
}

pub fn set_nav_start(realm: RealmId, at: f64) {
    with(|host| {
        let epoch = host.epoch_ms;
        let entry = &mut host.realms[realm as usize];
        entry.nav_start = at;
        entry.time_origin = epoch + at;
    });
}

pub fn queue_task(realm: RealmId, task: TaskFn) {
    with(|host| host.tasks.push_back((realm, task)));
}

pub fn add_timer(timer: Timer, delay_ms: f64) -> u32 {
    with(|host| {
        let id = host.next_timer;
        host.next_timer += 1;
        let nesting = host.current_nesting + 1;
        let mut delay = if delay_ms.is_finite() && delay_ms > 0.0 {
            delay_ms
        } else {
            0.0
        };
        if nesting > 5 && delay < 4.0 {
            delay = 4.0;
        }
        let due = Instant::now() + Duration::from_secs_f64(delay / 1000.0);
        host.timer_seq += 1;
        host.timer_queue.push(Reverse((due, host.timer_seq, id)));
        host.timers.insert(id, Timer { nesting, ..timer });
        id
    })
}

pub fn clear_timer(id: u32) {
    with(|host| {
        host.timers.remove(&id);
    });
}

pub fn to_string<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    value: v8::Local<'s, v8::Value>,
) -> Result<String, Throw> {
    match value.to_string(scope) {
        Some(text) => Ok(text.to_rust_string_lossy(scope)),
        None => Err(Throw::Pending),
    }
}

pub fn report_exception<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    exception: v8::Local<'s, v8::Value>,
    label: &str,
) {
    let mut text = exception.to_rust_string_lossy(scope);
    if let Some(object) = exception.to_object(scope).filter(|_| exception.is_object()) {
        let stack_key = bindings::v8_str(scope, "stack");
        if let Some(stack) = object
            .get(scope, stack_key.into())
            .filter(|value| value.is_string())
        {
            text = stack.to_rust_string_lossy(scope);
        }
    }
    let line = format!(
        "[{label}] {}",
        text.lines().take(6).collect::<Vec<_>>().join(" | ")
    );
    if std::env::var("CF_ERRORS").is_ok() || with(|host| host.log) {
        eprintln!("script error {line}");
    }
    with(|host| host.errors.push(line));
}

thread_local! {
  static JS_DEPTH: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
  static JS_TIME: RefCell<HashMap<(Option<RealmId>, String), f64>> = RefCell::new(HashMap::new());
}

pub fn js_enter() -> Option<f64> {
    let depth = JS_DEPTH.with(|depth| {
        depth.set(depth.get() + 1);
        depth.get()
    });
    (depth == 1).then(host_now)
}

pub fn js_exit(entry: Option<f64>, realm: Option<RealmId>, label: &str) {
    JS_DEPTH.with(|depth| depth.set(depth.get().saturating_sub(1)));
    let Some(started) = entry else { return };
    let elapsed = host_now() - started;
    JS_TIME.with(|time| {
        *time
            .borrow_mut()
            .entry((realm, label.to_string()))
            .or_default() += elapsed
    });
    if elapsed >= 4.0 {
        log(format!(
            "{started:8.1} js realm {} {label} {elapsed:.1} ms",
            realm
                .map(|realm| realm.to_string())
                .unwrap_or_else(|| "-".into())
        ));
    }
}

pub fn js_time_report() -> Vec<String> {
    let mut rows: Vec<((Option<RealmId>, String), f64)> = JS_TIME.with(|time| {
        time.borrow()
            .iter()
            .map(|(key, value)| (key.clone(), *value))
            .collect()
    });
    rows.sort_by(|left, right| right.1.total_cmp(&left.1));
    rows.iter()
        .map(|((realm, label), ms)| {
            format!(
                "{ms:7.1} ms realm {} {label}",
                realm
                    .map(|realm| realm.to_string())
                    .unwrap_or_else(|| "-".into())
            )
        })
        .collect()
}

pub fn run_script<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    realm: RealmId,
    source: &str,
    url: &str,
    line: i32,
    column: i32,
) -> Option<v8::Local<'s, v8::Value>> {
    let context = context_of(scope, realm);
    let scope = &mut v8::ContextScope::new(scope, context);
    let entry = js_enter();
    v8::tc_scope!(let tc, scope);
    let code = bindings::v8_str(tc, source);
    let name = bindings::v8_str(tc, url);
    let origin = v8::ScriptOrigin::new(
        tc,
        name.into(),
        line,
        column,
        false,
        -1,
        None,
        false,
        false,
        false,
        None,
    );
    let result = v8::Script::compile(tc, code, Some(&origin)).and_then(|script| script.run(tc));
    js_exit(entry, Some(realm), "script");
    if result.is_none() {
        if let Some(exception) = tc.exception() {
            let label = with(|host| host.realms[realm as usize].label);
            report_exception(tc, exception, label);
            crate::impls::window::fire_error_event(tc, realm, exception);
        }
        return None;
    }
    result.map(|value| v8::Local::new(tc, value))
}
