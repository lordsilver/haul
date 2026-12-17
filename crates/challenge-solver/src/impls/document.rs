use super::util::*;
use crate::bindings::{Kind, Throw};
use crate::dom::{NodeData, NodeId, Ns};
use crate::h;
use crate::host::{self, Backing, dom, dom_mut, with};
use crate::impls::Entry;
use crate::impls::collections::Filter;

fn this_doc<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    args: &v8::FunctionCallbackArguments<'s>,
) -> Result<NodeId, Throw> {
    let node = host::this_node(scope, args)?;
    if dom(|dom| matches!(dom.node(node).data, NodeData::Document(_))) {
        Ok(node)
    } else {
        Err(Throw::Type("Illegal invocation".into()))
    }
}

pub fn doc_realm(doc: NodeId) -> Option<crate::dom::RealmId> {
    dom(|dom| dom.doc_data(doc).realm)
}

h!(url(scope, args, rv) {
  let doc = this_doc(scope, args)?;
  let url = dom(|dom| dom.doc_data(doc).url.clone());
  set_str(scope, rv, &url)
});

h!(compat_mode(scope, args, rv) {
  let doc = this_doc(scope, args)?;
  let quirks = dom(|dom| dom.doc_data(doc).quirks);
  set_str(scope, rv, if quirks { "BackCompat" } else { "CSS1Compat" })
});

h!(character_set(scope, args, rv) {
  set_str(scope, rv, "UTF-8")
});

h!(content_type(scope, args, rv) {
  let doc = this_doc(scope, args)?;
  let kind = dom(|dom| dom.doc_data(doc).content_type.clone());
  set_str(scope, rv, &kind)
});

h!(doctype(scope, args, rv) {
  let doc = this_doc(scope, args)?;
  let doctype = dom(|dom| dom.children(doc).into_iter().find(|id| matches!(dom.node(*id).data, NodeData::Doctype { .. })));
  set_node(scope, rv, doctype)
});

h!(document_element(scope, args, rv) {
  let doc = this_doc(scope, args)?;
  let element = dom(|dom| dom.document_element(doc));
  set_node(scope, rv, element)
});

h!(body(scope, args, rv) {
  let doc = this_doc(scope, args)?;
  let body = dom(|dom| dom.body(doc));
  set_node(scope, rv, body)
});

h!(set_body(scope, args, rv) {
  let doc = this_doc(scope, args)?;
  let node = arg_node(scope, args, 0, "body", "Document")?;
  let html = dom(|dom| dom.document_element(doc));
  if let Some(html) = html {
    let existing = dom(|dom| dom.body(doc));
    if let Some(existing) = existing {
      dom_mut(|dom| dom.remove(html, existing));
    }
    crate::impls::node::insert_node(scope, html, node, None);
  }
  Ok(())
});

h!(head(scope, args, rv) {
  let doc = this_doc(scope, args)?;
  let head = dom(|dom| dom.head(doc));
  set_node(scope, rv, head)
});

h!(ready_state(scope, args, rv) {
  let doc = this_doc(scope, args)?;
  let state = dom(|dom| dom.doc_data(doc).ready_state);
  set_str(scope, rv, state)
});

h!(current_script(scope, args, rv) {
  let doc = this_doc(scope, args)?;
  let script = dom(|dom| dom.doc_data(doc).current_script);
  set_node(scope, rv, script)
});

h!(default_view(scope, args, rv) {
  let doc = this_doc(scope, args)?;
  match doc_realm(doc).filter(|realm| with(|host| host.realms[*realm as usize].doc == doc && !host.realms[*realm as usize].closed)) {
    Some(realm) => {
      let viewer = host::realm_of_context(scope);
      rv.set(crate::impls::window::window_view(scope, viewer, realm));
    }
    None => rv.set_null(),
  }
  Ok(())
});

h!(title(scope, args, rv) {
  let doc = this_doc(scope, args)?;
  let title = dom(|dom| {
    let element = dom.descendants(doc).into_iter().find(|id| dom.node(*id).is_html("title"))?;
    let text = dom.child_text(element);
    Some(text.split_ascii_whitespace().collect::<Vec<_>>().join(" "))
  });
  set_str(scope, rv, &title.unwrap_or_default())
});

h!(set_title(scope, args, rv) {
  let doc = this_doc(scope, args)?;
  let value = arg_string(scope, args, 0)?;
  let existing = dom(|dom| dom.descendants(doc).into_iter().find(|id| dom.node(*id).is_html("title")));
  let element = match existing {
    Some(element) => element,
    None => {
      let Some(head) = dom(|dom| dom.head(doc)) else { return Ok(()) };
      let element = dom_mut(|dom| dom.create_element(doc, Ns::Html, "title", None, Vec::new()));
      crate::impls::node::insert_node(scope, head, element, None);
      element
    }
  };
  crate::impls::node::replace_all_with_text(scope, element, &value);
  Ok(())
});

h!(dir(scope, args, rv) {
  let doc = this_doc(scope, args)?;
  let value = dom(|dom| dom.document_element(doc).and_then(|html| dom.attr(html, "dir").map(str::to_string)).unwrap_or_default());
  set_str(scope, rv, &value)
});

h!(set_dir(scope, args, rv) {
  let doc = this_doc(scope, args)?;
  let value = arg_string(scope, args, 0)?;
  if let Some(html) = dom(|dom| dom.document_element(doc)) {
    crate::impls::node::set_attribute_now(scope, html, "dir", &value);
  }
  Ok(())
});

h!(referrer(scope, args, rv) {
  let doc = this_doc(scope, args)?;
  let referrer = doc_realm(doc).map(|realm| with(|host| host.realms[realm as usize].referrer.clone())).unwrap_or_default();
  set_str(scope, rv, &referrer)
});

h!(domain(scope, args, rv) {
  let doc = this_doc(scope, args)?;
  let origin = doc_realm(doc).map(|realm| with(|host| host.realms[realm as usize].origin.clone())).unwrap_or_else(|| dom(|dom| dom.doc_data(doc).url.clone()));
  let host_name = url::Url::parse(&origin).ok().and_then(|url| url.host_str().map(str::to_string)).unwrap_or_default();
  set_str(scope, rv, &host_name)
});

h!(cookie(scope, args, rv) {
  let doc = this_doc(scope, args)?;
  let cookies = doc_realm(doc).map(crate::impls::misc::document_cookie).unwrap_or_default();
  set_str(scope, rv, &cookies)
});

h!(set_cookie(scope, args, rv) {
  let doc = this_doc(scope, args)?;
  let value = arg_string(scope, args, 0)?;
  if let Some(realm) = doc_realm(doc) {
    crate::impls::misc::set_document_cookie(realm, &value);
  }
  Ok(())
});

h!(last_modified(scope, args, rv) {
  let now = chrono_like_now();
  set_str(scope, rv, &now)
});

fn two(value: u64) -> String {
    format!("{value:02}")
}

pub fn chrono_like_now() -> String {
    let seconds =
        (host::now_epoch_ms() / 1000.0) as i64 + crate::impls::misc::timezone_offset_minutes() * 60;
    let days = seconds.div_euclid(86400);
    let rem = seconds.rem_euclid(86400) as u64;
    let (year, month, day) = civil_from_days(days);
    format!(
        "{}/{}/{} {}:{}:{}",
        two(month as u64),
        two(day as u64),
        year,
        two(rem / 3600),
        two(rem % 3600 / 60),
        two(rem % 60)
    )
}

pub fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719468;
    let era = z.div_euclid(146097);
    let doe = z.rem_euclid(146097);
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

h!(hidden(scope, args, rv) {
  rv.set_bool(false);
  Ok(())
});

h!(visibility_state(scope, args, rv) {
  set_str(scope, rv, "visible")
});

h!(has_focus(scope, args, rv) {
  let doc = this_doc(scope, args)?;
  let realm = doc_realm(doc);
  let top = realm.map(|realm| with(|host| host.realms[realm as usize].parent.is_none())).unwrap_or(false);
  rv.set_bool(top);
  Ok(())
});

h!(active_element(scope, args, rv) {
  let doc = this_doc(scope, args)?;
  let focused = with(|host| host.misc.get("focus").and_then(|value| value.downcast_ref::<Vec<(NodeId, NodeId)>>()).and_then(|focus| focus.iter().find(|(owner, _)| *owner == doc).map(|(_, node)| *node)));
  let element = focused.or_else(|| dom(|dom| dom.body(doc)));
  set_node(scope, rv, element)
});

pub fn create_element_now(doc: NodeId, ns: Ns, local: &str, prefix: Option<String>) -> NodeId {
    dom_mut(|dom| dom.create_element(doc, ns, local, prefix, Vec::new()))
}

fn valid_element_name(name: &str) -> bool {
    let mut chars = name.chars();
    match chars.next() {
        Some(first)
            if first.is_ascii_alphabetic()
                || first == '_'
                || first == ':'
                || (first as u32) > 0x7f => {}
        _ => return false,
    }
    chars.all(|character| {
        character.is_ascii_alphanumeric()
            || matches!(character, '-' | '_' | ':' | '.')
            || (character as u32) > 0x7f
    })
}

h!(create_element(scope, args, rv) {
  let doc = this_doc(scope, args)?;
  need(args, 1, "createElement", "Document")?;
  let name = arg_string(scope, args, 0)?;
  if !valid_element_name(&name) {
    return Err(Throw::Dom("InvalidCharacterError", format!("Failed to execute 'createElement' on 'Document': The tag name provided ('{name}') is not a valid name.")));
  }
  let is_html = dom(|dom| dom.doc_data(doc).is_html);
  let local = if is_html { name.to_ascii_lowercase() } else { name };
  let node = create_element_now(doc, Ns::Html, &local, None);
  set_node(scope, rv, Some(node))
});

h!(create_element_ns(scope, args, rv) {
  let doc = this_doc(scope, args)?;
  need(args, 2, "createElementNS", "Document")?;
  let ns = arg_opt_string(scope, args, 0)?.unwrap_or_default();
  let qualified = arg_string(scope, args, 1)?;
  if !valid_element_name(&qualified) {
    return Err(Throw::Dom("InvalidCharacterError", format!("Failed to execute 'createElementNS' on 'Document': The qualified name provided ('{qualified}') contains the invalid name-start character '{}'.", qualified.chars().next().unwrap_or(' '))));
  }
  let (prefix, local) = match qualified.split_once(':') {
    Some((prefix, local)) => (Some(prefix.to_string()), local.to_string()),
    None => (None, qualified),
  };
  let node = create_element_now(doc, Ns::from_uri(&ns), &local, prefix);
  set_node(scope, rv, Some(node))
});

h!(create_document_fragment(scope, args, rv) {
  let doc = this_doc(scope, args)?;
  let node = dom_mut(|dom| dom.add(doc, NodeData::Fragment));
  set_node(scope, rv, Some(node))
});

h!(create_text_node(scope, args, rv) {
  let doc = this_doc(scope, args)?;
  need(args, 1, "createTextNode", "Document")?;
  let text = arg_string(scope, args, 0)?;
  let node = dom_mut(|dom| dom.add(doc, NodeData::Text(text)));
  set_node(scope, rv, Some(node))
});

h!(create_comment(scope, args, rv) {
  let doc = this_doc(scope, args)?;
  need(args, 1, "createComment", "Document")?;
  let text = arg_string(scope, args, 0)?;
  let node = dom_mut(|dom| dom.add(doc, NodeData::Comment(text)));
  set_node(scope, rv, Some(node))
});

h!(create_attribute(scope, args, rv) {
  let doc = this_doc(scope, args)?;
  let name = arg_string(scope, args, 0)?.to_ascii_lowercase();
  let node = dom_mut(|dom| dom.add(doc, NodeData::Attr { owner: None, ns: None, prefix: None, local: name, value: String::new() }));
  set_node(scope, rv, Some(node))
});

h!(import_node(scope, args, rv) {
  let doc = this_doc(scope, args)?;
  need(args, 1, "importNode", "Document")?;
  let node = arg_node(scope, args, 0, "importNode", "Document")?;
  let deep = arg_bool(scope, args, 1);
  let copy = dom_mut(|dom| {
    let copy = crate::impls::node::clone_node(dom, node, doc, deep);
    dom.inserted.clear();
    dom.mutations.retain(|mutation| !matches!(mutation, crate::dom::Mutation::ChildList { .. }));
    copy
  });
  set_node(scope, rv, Some(copy))
});

h!(adopt_node(scope, args, rv) {
  let doc = this_doc(scope, args)?;
  let node = arg_node(scope, args, 0, "adoptNode", "Document")?;
  if let Some(parent) = dom(|dom| dom.node(node).parent) {
    dom_mut(|dom| dom.remove(parent, node));
  }
  dom_mut(|dom| dom.set_doc_recursive(node, doc));
  crate::impls::node::run_insertion_steps(scope);
  rv.set(args.get(0));
  Ok(())
});

h!(create_event(scope, args, rv) {
  let name = arg_string(scope, args, 0)?;
  let iface = match name.to_ascii_lowercase().as_str() {
    "event" | "events" | "htmlevents" | "svgevents" => "Event",
    "mouseevent" | "mouseevents" => "MouseEvent",
    "uievent" | "uievents" => "UIEvent",
    "customevent" => "CustomEvent",
    "messageevent" => "MessageEvent",
    "keyboardevent" => "KeyboardEvent",
    "focusevent" => "FocusEvent",
    "errorevent" => "ErrorEvent",
    "progressevent" => "ProgressEvent",
    "touchevent" => "TouchEvent",
    "compositionevent" => "CompositionEvent",
    "textevent" => "TextEvent",
    "storageevent" => "StorageEvent",
    "hashchangeevent" => "HashChangeEvent",
    "popstateevent" => "PopStateEvent",
    "pagetransitionevent" => "PageTransitionEvent",
    "beforeunloadevent" => "BeforeUnloadEvent",
    "dragevent" => "DragEvent",
    _ => return Err(Throw::Dom("NotSupportedError", format!("Failed to execute 'createEvent' on 'Document': The provided event type (\"{name}\") is invalid."))),
  };
  let realm = host::realm_of_context(scope);
  let stamp = crate::impls::performance::now(realm);
  let mut data = host::EventData::new("", false, false, false, stamp);
  data.initialized = false;
  let (_, object) = crate::impls::events::create_event(scope, realm, iface, data);
  rv.set(object.into());
  Ok(())
});

macro_rules! collection_getter {
  ($name:ident, $filter:expr) => {
    h!($name(scope, args, rv) {
      let doc = this_doc(scope, args)?;
      let collection = crate::impls::collections::live_collection(scope, doc, $filter);
      rv.set(collection.into());
      Ok(())
    });
  };
}

collection_getter!(images, Filter::Images);
collection_getter!(embeds, Filter::Embeds);
collection_getter!(links, Filter::Links);
collection_getter!(forms, Filter::Forms);
collection_getter!(scripts, Filter::Scripts);
collection_getter!(anchors, Filter::Anchors);
collection_getter!(applets, Filter::Class(Vec::new()));

h!(implementation(scope, args, rv) {
  let doc = this_doc(scope, args)?;
  let realm = doc_realm(doc).unwrap_or(0);
  let object = crate::impls::window::singleton(scope, realm, "implementation", "DOMImplementation", || Backing::Plain);
  rv.set(object.into());
  Ok(())
});

h!(create_html_document(scope, args, rv) {
  let realm = host::realm_of_context(scope);
  let doc = dom_mut(|dom| dom.create_document(None, "about:blank", true));
  crate::impls::frames::blank_document_for(doc);
  dom_mut(|dom| {
    let _ = realm;
    dom.doc_data_mut(doc).realm = None;
  });
  if args.length() > 0 && !args.get(0).is_undefined() {
    let title = arg_string(scope, args, 0)?;
    let head = dom(|dom| dom.head(doc)).unwrap();
    let element = dom_mut(|dom| dom.create_element(doc, Ns::Html, "title", None, Vec::new()));
    dom_mut(|dom| dom.insert(head, element, None));
    crate::impls::node::replace_all_with_text(scope, element, &title);
  }
  let id = host::add_object(Backing::Node(doc), realm);
  with(|host| host.dom.node_mut(doc).obj = Some(id));
  let object = host::create_wrapper(scope, id, "HTMLDocument");
  rv.set(object.into());
  Ok(())
});

h!(has_feature(scope, args, rv) {
  rv.set_bool(true);
  Ok(())
});

h!(open(scope, args, rv) {
  let doc = this_doc(scope, args)?;
  dom_mut(|dom| {
    dom.remove_all_children(doc);
    dom.doc_data_mut(doc).ready_state = "loading";
  });
  crate::impls::node::run_insertion_steps(scope);
  with(|host| {
    let entry = host.misc.entry("open-documents").or_insert_with(|| Box::new(Vec::<(NodeId, String)>::new()));
    if let Some(open) = entry.downcast_mut::<Vec<(NodeId, String)>>() {
      open.retain(|(owner, _)| *owner != doc);
      open.push((doc, String::new()));
    }
  });
  rv.set(args.this().into());
  Ok(())
});

fn append_written(doc: NodeId, text: &str) -> bool {
    with(|host| {
        let Some(open) = host
            .misc
            .get_mut("open-documents")
            .and_then(|value| value.downcast_mut::<Vec<(NodeId, String)>>())
        else {
            return false;
        };
        match open.iter_mut().find(|(owner, _)| *owner == doc) {
            Some((_, buffer)) => {
                buffer.push_str(text);
                true
            }
            None => false,
        }
    })
}

h!(write(scope, args, rv) {
  let doc = this_doc(scope, args)?;
  let mut text = String::new();
  for index in 0..args.length() {
    text.push_str(&arg_string(scope, args, index)?);
  }
  if !append_written(doc, &text) {
    let has_children = dom(|dom| dom.node(doc).first_child.is_some());
    if has_children {
      if let Some(body) = dom(|dom| dom.body(doc)) {
        let fragment = crate::html::parse_fragment(doc, "body", Ns::Html, &text);
        crate::impls::node::insert_node(scope, body, fragment, None);
      }
      return Ok(());
    }
    dom_mut(|dom| dom.remove_all_children(doc));
    append_written(doc, &text);
    with(|host| {
      let entry = host.misc.entry("open-documents").or_insert_with(|| Box::new(Vec::<(NodeId, String)>::new()));
      if let Some(open) = entry.downcast_mut::<Vec<(NodeId, String)>>() {
        open.push((doc, text));
      }
    });
  }
  Ok(())
});

h!(close(scope, args, rv) {
  let doc = this_doc(scope, args)?;
  let written = with(|host| {
    let open = host.misc.get_mut("open-documents").and_then(|value| value.downcast_mut::<Vec<(NodeId, String)>>())?;
    let index = open.iter().position(|(owner, _)| *owner == doc)?;
    Some(open.remove(index).1)
  });
  if let Some(written) = written {
    let realm = doc_realm(doc);
    match realm {
      Some(realm) => {
        let context = host::context_of(scope, realm);
        let scope = &mut v8::ContextScope::new(scope, context);
        crate::html::parse_document(scope, doc, &written, |scope, node, line| crate::impls::scripts::parser_script(scope, node, line));
      }
      None => crate::html::parse_inert_document(doc, &written),
    }
    dom_mut(|dom| dom.doc_data_mut(doc).ready_state = "complete");
  }
  Ok(())
});

h!(style_sheets(scope, args, rv) {
  let doc = this_doc(scope, args)?;
  let list = crate::impls::css::style_sheet_list(scope, doc);
  rv.set(list.into());
  Ok(())
});

h!(adopted_style_sheets(scope, args, rv) {
  rv.set(v8::Array::new(scope, 0).into());
  Ok(())
});

h!(fonts(scope, args, rv) {
  let doc = this_doc(scope, args)?;
  let realm = doc_realm(doc).unwrap_or_else(|| host::realm_of_context(scope));
  let object = crate::impls::window::singleton(scope, realm, "fonts", "FontFaceSet", || Backing::Plain);
  rv.set(object.into());
  Ok(())
});

h!(scrolling_element(scope, args, rv) {
  let doc = this_doc(scope, args)?;
  let quirks = dom(|dom| dom.doc_data(doc).quirks);
  let element = if quirks { dom(|dom| dom.body(doc)) } else { dom(|dom| dom.document_element(doc)) };
  set_node(scope, rv, element)
});

h!(true_getter(scope, args, rv) {
  rv.set_bool(true);
  Ok(())
});

h!(false_getter(scope, args, rv) {
  rv.set_bool(false);
  Ok(())
});

h!(null_getter(scope, args, rv) {
  rv.set_null();
  Ok(())
});

h!(design_mode(scope, args, rv) {
  set_str(scope, rv, "off")
});

h!(get_selection(scope, args, rv) {
  let realm = host::realm_of_context(scope);
  let object = crate::impls::window::singleton(scope, realm, "selection", "Selection", || Backing::Plain);
  rv.set(object.into());
  Ok(())
});

h!(element_from_point(scope, args, rv) {
  let doc = this_doc(scope, args)?;
  let body = dom(|dom| dom.body(doc));
  set_node(scope, rv, body)
});

h!(create_node_iterator(scope, args, rv) {
  crate::impls::misc::create_traversal(scope, args, rv, "NodeIterator")
});

h!(create_tree_walker(scope, args, rv) {
  crate::impls::misc::create_traversal(scope, args, rv, "TreeWalker")
});

h!(create_range(scope, args, rv) {
  let realm = host::realm_of_context(scope);
  let object = host::wrap_new(scope, Backing::Plain, realm, "Range");
  rv.set(object.into());
  Ok(())
});

h!(document_constructor(scope, args, rv) {
  let realm = host::realm_of_context(scope);
  let doc = dom_mut(|dom| dom.create_document(None, "about:blank", false));
  let _ = realm;
  crate::impls::node::bind_node(scope, args, doc);
  Ok(())
});

thread_local! {
  static ALL: std::cell::RefCell<std::collections::HashMap<NodeId, v8::Global<v8::Object>>> = std::cell::RefCell::new(std::collections::HashMap::new());
}

thread_local! {
  static FACTORY: std::cell::RefCell<Option<v8::Global<v8::Function>>> = const { std::cell::RefCell::new(None) };
}

pub fn prepare_undetectable<'s>(scope: &mut v8::PinScope<'s, '_>) {
    static NATIVES: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let guard = NATIVES.lock().expect("natives syntax lock");
    v8::V8::set_flags_from_string("--allow-natives-syntax");
    let source = crate::bindings::v8_str(scope, "(function () { return %GetUndetectable(); })");
    let factory = v8::Script::compile(scope, source, None)
        .and_then(|script| script.run(scope))
        .and_then(|value| v8::Local::<v8::Function>::try_from(value).ok());
    v8::V8::set_flags_from_string("--no-allow-natives-syntax");
    drop(guard);
    if let Some(factory) = factory {
        let global = v8::Global::new(scope, factory);
        FACTORY.with(|stored| *stored.borrow_mut() = Some(global));
    }
}

fn undetectable<'s>(scope: &mut v8::PinScope<'s, '_>) -> Option<v8::Local<'s, v8::Object>> {
    let factory = FACTORY.with(|stored| {
        stored
            .borrow()
            .as_ref()
            .map(|global| v8::Local::new(scope, global))
    })?;
    let undefined = v8::undefined(scope).into();
    factory
        .call(scope, undefined, &[])
        .and_then(|value| value.to_object(scope))
}

h!(all(scope, args, rv) {
  let doc = this_doc(scope, args)?;
  let existing = ALL.with(|all| all.borrow().get(&doc).map(|global| v8::Local::new(scope, global)));
  let object = match existing {
    Some(object) => object,
    None => {
      let Some(object) = undetectable(scope) else {
        rv.set_undefined();
        return Ok(());
      };
      if let Some(constructor) = crate::bindings::iface_id("HTMLAllCollection").and_then(|iface| crate::bindings::interface_object(scope, iface))
        && let Some(prototype) = get_prop(scope, constructor.into(), "prototype") {
          object.set_prototype(scope, prototype);
        }
      let global = v8::Global::new(scope, object);
      ALL.with(|all| all.borrow_mut().insert(doc, global));
      object
    }
  };
  let elements: Vec<NodeId> = dom(|dom| dom.element_descendants(doc));
  for (index, element) in elements.iter().enumerate() {
    let value = host::wrap_node(scope, *element).into();
    object.set_index(scope, index as u32, value);
  }
  rv.set(object.into());
  Ok(())
});

h!(timeline(scope, args, rv) {
  let doc = this_doc(scope, args)?;
  let realm = doc_realm(doc).unwrap_or(0);
  let object = crate::impls::window::singleton(scope, realm, "timeline", "DocumentTimeline", || Backing::Plain);
  rv.set(object.into());
  Ok(())
});

pub fn entries() -> Vec<Entry> {
    use Kind::*;
    vec![
        ("Document", "URL", Get, url),
        ("Document", "documentURI", Get, url),
        ("Document", "compatMode", Get, compat_mode),
        ("Document", "characterSet", Get, character_set),
        ("Document", "charset", Get, character_set),
        ("Document", "inputEncoding", Get, character_set),
        ("Document", "contentType", Get, content_type),
        ("Document", "doctype", Get, doctype),
        ("Document", "documentElement", Get, document_element),
        ("Document", "body", Get, body),
        ("Document", "body", Set, set_body),
        ("Document", "head", Get, head),
        ("Document", "readyState", Get, ready_state),
        ("Document", "currentScript", Get, current_script),
        ("Document", "defaultView", Get, default_view),
        ("Document", "title", Get, title),
        ("Document", "title", Set, set_title),
        ("Document", "dir", Get, dir),
        ("Document", "dir", Set, set_dir),
        ("Document", "referrer", Get, referrer),
        ("Document", "domain", Get, domain),
        ("Document", "cookie", Get, cookie),
        ("Document", "cookie", Set, set_cookie),
        ("Document", "lastModified", Get, last_modified),
        ("Document", "hidden", Get, hidden),
        ("Document", "webkitHidden", Get, hidden),
        ("Document", "visibilityState", Get, visibility_state),
        ("Document", "webkitVisibilityState", Get, visibility_state),
        ("Document", "hasFocus", Method, has_focus),
        ("Document", "activeElement", Get, active_element),
        ("Document", "createElement", Method, create_element),
        ("Document", "createElementNS", Method, create_element_ns),
        (
            "Document",
            "createDocumentFragment",
            Method,
            create_document_fragment,
        ),
        ("Document", "createTextNode", Method, create_text_node),
        ("Document", "createComment", Method, create_comment),
        ("Document", "createAttribute", Method, create_attribute),
        ("Document", "importNode", Method, import_node),
        ("Document", "adoptNode", Method, adopt_node),
        ("Document", "createEvent", Method, create_event),
        ("Document", "createRange", Method, create_range),
        (
            "Document",
            "createNodeIterator",
            Method,
            create_node_iterator,
        ),
        ("Document", "createTreeWalker", Method, create_tree_walker),
        ("Document", "images", Get, images),
        ("Document", "embeds", Get, embeds),
        ("Document", "plugins", Get, embeds),
        ("Document", "links", Get, links),
        ("Document", "forms", Get, forms),
        ("Document", "scripts", Get, scripts),
        ("Document", "anchors", Get, anchors),
        ("Document", "applets", Get, applets),
        ("Document", "implementation", Get, implementation),
        ("Document", "open", Method, open),
        ("Document", "write", Method, write),
        ("Document", "writeln", Method, write),
        ("Document", "close", Method, close),
        ("Document", "styleSheets", Get, style_sheets),
        ("Document", "adoptedStyleSheets", Get, adopted_style_sheets),
        ("Document", "fonts", Get, fonts),
        ("Document", "scrollingElement", Get, scrolling_element),
        ("Document", "fullscreenEnabled", Get, true_getter),
        ("Document", "webkitFullscreenEnabled", Get, true_getter),
        ("Document", "pictureInPictureEnabled", Get, true_getter),
        ("Document", "fullscreen", Get, false_getter),
        ("Document", "webkitIsFullScreen", Get, false_getter),
        ("Document", "wasDiscarded", Get, false_getter),
        ("Document", "prerendering", Get, false_getter),
        ("Document", "xmlStandalone", Get, false_getter),
        ("Document", "fullscreenElement", Get, null_getter),
        ("Document", "webkitFullscreenElement", Get, null_getter),
        (
            "Document",
            "webkitCurrentFullScreenElement",
            Get,
            null_getter,
        ),
        ("Document", "pointerLockElement", Get, null_getter),
        ("Document", "pictureInPictureElement", Get, null_getter),
        ("Document", "xmlEncoding", Get, null_getter),
        ("Document", "xmlVersion", Get, null_getter),
        ("Document", "rootElement", Get, null_getter),
        ("Document", "designMode", Get, design_mode),
        ("Document", "getSelection", Method, get_selection),
        ("Document", "elementFromPoint", Method, element_from_point),
        ("Document", "all", Get, all),
        ("Document", "timeline", Get, timeline),
        ("Document", "constructor", Construct, document_constructor),
        (
            "DOMImplementation",
            "createHTMLDocument",
            Method,
            create_html_document,
        ),
        ("DOMImplementation", "hasFeature", Method, has_feature),
    ]
}
