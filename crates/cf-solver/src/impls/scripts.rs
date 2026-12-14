use crate::dom::{NodeData, NodeId, RealmId};
use crate::host::{self, dom, dom_mut, with};
use crate::net::{self, Request};
use std::cell::RefCell;
use std::collections::HashMap;

thread_local! {
  static LOAD_DELAY: RefCell<HashMap<RealmId, usize>> = RefCell::new(HashMap::new());
  static LOADED: RefCell<HashMap<RealmId, bool>> = RefCell::new(HashMap::new());
}

pub fn install_engine_overrides<'s>(_scope: &mut v8::PinScope<'s, '_>, _realm: RealmId) {}

pub fn realm_of_node(node: NodeId) -> Option<RealmId> {
    dom(|dom| {
        let doc = dom.node(node).doc;
        match &dom.node(doc).data {
            NodeData::Document(data) => data.realm,
            _ => None,
        }
    })
}

pub fn delay_load(realm: RealmId) {
    LOAD_DELAY.with(|delay| *delay.borrow_mut().entry(realm).or_insert(0) += 1);
}

pub fn release_load<'s>(scope: &mut v8::PinScope<'s, '_>, realm: RealmId) {
    let remaining = LOAD_DELAY.with(|delay| {
        let mut delay = delay.borrow_mut();
        let count = delay.entry(realm).or_insert(1);
        *count = count.saturating_sub(1);
        *count
    });
    if remaining == 0 {
        maybe_finish_load(scope, realm);
    }
}

fn script_url(node: NodeId) -> Option<String> {
    let (src, base) = dom(|dom| {
        (
            dom.attr(node, "src").map(str::to_string),
            dom.doc_data(dom.node(node).doc).url.clone(),
        )
    });
    let src = src?;
    if src.is_empty() {
        return None;
    }
    Some(crate::impls::location::resolve_url(&base, &src))
}

fn is_classic(node: NodeId) -> bool {
    dom(|dom| {
        let kind = dom
            .attr(node, "type")
            .map(|value| value.trim().to_ascii_lowercase());
        matches!(
            kind.as_deref(),
            None | Some("")
                | Some("text/javascript")
                | Some("application/javascript")
                | Some("module")
        )
    })
}

pub fn execute<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    node: NodeId,
    source: &str,
    url: &str,
    line: i32,
) {
    let rewritten = crate::rewrite::script(url, source);
    let source = rewritten.as_deref().unwrap_or(source);
    let Some(realm) = realm_of_node(node) else {
        return;
    };
    if with(|host| host.realms[realm as usize].closed) {
        return;
    }
    let doc = dom(|dom| dom.node(node).doc);
    let previous = dom_mut(|dom| dom.doc_data_mut(doc).current_script.replace(node));
    host::log(format!(
        "script run realm {realm} {} bytes {}",
        source.len(),
        &url[..url.floor_char_boundary(100)]
    ));
    if let Ok(directory) = std::env::var("CF_DUMP_SCRIPTS") {
        let name = format!(
            "{directory}/realm{realm}-{}-{}.js",
            source.len(),
            url.chars()
                .map(|character| if character.is_ascii_alphanumeric() {
                    character
                } else {
                    '_'
                })
                .collect::<String>()
                .chars()
                .rev()
                .take(40)
                .collect::<String>()
        );
        let _ = std::fs::create_dir_all(&directory);
        let _ = std::fs::write(name, source);
    }
    host::run_script(scope, realm, source, url, line, 0);
    dom_mut(|dom| dom.doc_data_mut(doc).current_script = previous);
    crate::impls::node::run_insertion_steps(scope);
}

pub fn script_connected<'s>(scope: &mut v8::PinScope<'s, '_>, node: NodeId) {
    let (started, parser_inserted) = dom(|dom| {
        dom.node(node)
            .element()
            .map(|element| (element.already_started, element.parser_inserted))
            .unwrap_or((true, false))
    });
    if started || parser_inserted || !is_classic(node) {
        return;
    }
    let src = script_url(node);
    let has_src = dom(|dom| dom.attr(node, "src").is_some());
    if !has_src && dom(|dom| dom.child_text(node)).is_empty() {
        return;
    }
    dom_mut(|dom| dom.node_mut(node).element_mut().unwrap().already_started = true);
    match src {
        Some(url) => fetch_script(node, url),
        None => {
            if has_src {
                return;
            }
            let (source, doc_url) = dom(|dom| {
                (
                    dom.child_text(node),
                    dom.doc_data(dom.node(node).doc).url.clone(),
                )
            });
            execute(scope, node, &source, &doc_url, 0);
        }
    }
}

fn fetch_script(node: NodeId, url: String) {
    let Some(realm) = realm_of_node(node) else {
        return;
    };
    delay_load(realm);
    let (label, referrer) = with(|host| {
        (
            host.realms[realm as usize].label,
            host.realms[realm as usize].url.clone(),
        )
    });
    let request = Request {
        method: "GET".into(),
        url: url.clone(),
        headers: Vec::new(),
        body: None,
        context: label,
        kind: "script",
        referrer: Some(referrer),
    };
    net::send(
        request,
        Box::new(move |scope, response| {
            match response {
                Ok(response) if (200..300).contains(&response.status) => {
                    let source = String::from_utf8_lossy(&response.body).into_owned();
                    execute(scope, node, &source, &url, 0);
                    fire_element_event(scope, node, "load");
                }
                _ => fire_element_event(scope, node, "error"),
            }
            release_load(scope, realm);
        }),
    );
}

pub fn fire_element_event<'s>(scope: &mut v8::PinScope<'s, '_>, node: NodeId, kind: &str) {
    let Some(realm) = realm_of_node(node) else {
        return;
    };
    let context = host::context_of(scope, realm);
    let scope = &mut v8::ContextScope::new(scope, context);
    let target = host::node_obj(node);
    crate::impls::events::fire(scope, target, kind, false, false);
}

pub fn parser_script<'s>(scope: &mut v8::PinScope<'s, '_>, node: NodeId, line: u64) {
    if !is_classic(node) {
        return;
    }
    dom_mut(|dom| {
        if let Some(element) = dom.node_mut(node).element_mut() {
            element.already_started = true;
        }
    });
    match script_url(node) {
        Some(url) => fetch_script(node, url),
        None => {
            let (source, doc_url) = dom(|dom| {
                (
                    dom.child_text(node),
                    dom.doc_data(dom.node(node).doc).url.clone(),
                )
            });
            let line = line as i32 - source.matches('\n').count() as i32 - 1;
            execute(scope, node, &source, &doc_url, line.max(0));
        }
    }
}

fn set_ready_state<'s>(scope: &mut v8::PinScope<'s, '_>, realm: RealmId, state: &'static str) {
    let doc = with(|host| host.realms[realm as usize].doc);
    dom_mut(|dom| dom.doc_data_mut(doc).ready_state = state);
    let target = host::node_obj(doc);
    crate::impls::events::fire(scope, target, "readystatechange", false, false);
}

pub fn load_document<'s>(scope: &mut v8::PinScope<'s, '_>, realm: RealmId, html: &str) {
    let doc = with(|host| host.realms[realm as usize].doc);
    let context = host::context_of(scope, realm);
    let scope = &mut v8::ContextScope::new(scope, context);
    delay_load(realm);
    crate::html::parse_document(scope, doc, html, |scope, node, line| {
        parser_script(scope, node, line)
    });
    crate::impls::performance::mark_timing(realm, "domInteractive");
    set_ready_state(scope, realm, "interactive");
    let target = host::node_obj(doc);
    crate::impls::performance::mark_timing(realm, "domContentLoadedEventStart");
    crate::impls::events::fire(scope, target, "DOMContentLoaded", true, false);
    crate::impls::performance::mark_timing(realm, "domContentLoadedEventEnd");
    host::queue_task(realm, Box::new(move |scope| release_load(scope, realm)));
}

fn maybe_finish_load<'s>(scope: &mut v8::PinScope<'s, '_>, realm: RealmId) {
    if LOADED.with(|loaded| loaded.borrow().get(&realm).copied().unwrap_or(false)) {
        return;
    }
    let ready = with(|host| {
        let doc = host.realms[realm as usize].doc;
        host.dom.doc_data(doc).ready_state
    });
    if ready == "loading" {
        return;
    }
    LOADED.with(|loaded| loaded.borrow_mut().insert(realm, true));
    let context = host::context_of(scope, realm);
    let scope = &mut v8::ContextScope::new(scope, context);
    crate::impls::performance::mark_timing(realm, "domComplete");
    set_ready_state(scope, realm, "complete");
    let window = with(|host| host.realms[realm as usize].window);
    crate::impls::performance::mark_timing(realm, "loadEventStart");
    crate::impls::events::fire(scope, window, "load", false, false);
    crate::impls::performance::mark_timing(realm, "loadEventEnd");
    crate::impls::frames::child_loaded(scope, realm);
}

pub fn is_loaded(realm: RealmId) -> bool {
    LOADED.with(|loaded| loaded.borrow().get(&realm).copied().unwrap_or(false))
}

pub fn mark_loaded(realm: RealmId) {
    LOADED.with(|loaded| loaded.borrow_mut().insert(realm, true));
}
