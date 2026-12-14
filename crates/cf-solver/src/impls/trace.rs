use crate::dom::RealmId;
use crate::host;
use std::cell::RefCell;
use std::collections::HashMap;

#[allow(dead_code)]
pub struct MessageRecord {
    pub from: RealmId,
    pub to: RealmId,
    pub event: String,
    pub at: f64,
}

thread_local! {
  pub static MESSAGES: RefCell<Vec<MessageRecord>> = const { RefCell::new(Vec::new()) };
  static FORCED: RefCell<HashMap<String, Vec<u8>>> = RefCell::new(HashMap::new());
  pub static KEYS: RefCell<Vec<(String, Vec<u8>)>> = const { RefCell::new(Vec::new()) };
  pub static COOKIES: RefCell<Vec<(RealmId, String, String)>> = const { RefCell::new(Vec::new()) };
}

pub fn message<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    from: RealmId,
    to: RealmId,
    data: &v8::Global<v8::Value>,
) {
    let local = v8::Local::new(scope, data);
    let event = local
        .to_object(scope)
        .filter(|_| local.is_object())
        .and_then(|object| crate::impls::util::get_prop(scope, object, "event"))
        .filter(|value| value.is_string())
        .map(|value| value.to_rust_string_lossy(scope))
        .unwrap_or_default();
    let at = host::with(|host| host.started.elapsed().as_secs_f64() * 1000.0);
    MESSAGES.with(|messages| {
        messages.borrow_mut().push(MessageRecord {
            from,
            to,
            event,
            at,
        })
    });
}

pub fn has_message(event: &str) -> bool {
    MESSAGES.with(|messages| {
        messages
            .borrow()
            .iter()
            .any(|message| message.event == event)
    })
}

pub fn message_count() -> usize {
    MESSAGES.with(|messages| messages.borrow().len())
}

pub fn forced_key(label: &str) -> Option<Vec<u8>> {
    FORCED.with(|forced| forced.borrow().get(label).cloned())
}

pub fn session_key(label: &str, bytes: &[u8]) {
    KEYS.with(|keys| keys.borrow_mut().push((label.to_string(), bytes.to_vec())));
}

pub fn cookie_set(realm: RealmId, host_name: Option<&str>, name: &str, value: &str, expired: bool) {
    COOKIES.with(|cookies| {
        cookies
            .borrow_mut()
            .push((realm, name.to_string(), value.to_string()))
    });
    // The jar's copy is what a request and the clearance read: this record
    // is per thread, and both are built on others.
    if !name.is_empty()
        && let Some(host_name) = host_name
    {
        let session = crate::session::current();
        session
            .jar
            .lock()
            .expect("cookie jar")
            .set_issued(host_name, name, value, expired);
    }
}
