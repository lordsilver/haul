use super::util::*;
use crate::bindings::{Kind, Throw};
use crate::dom::{Dom, NodeId, Ns, ObjId};
use crate::h;
use crate::host::{self, Backing, dom};
use crate::impls::Entry;
use std::cell::RefCell;
use std::collections::HashMap;

#[derive(Clone, Debug)]
pub enum Filter {
    Children,
    Tag(String),
    TagNs(Option<String>, String),
    Class(Vec<String>),
    Forms,
    Images,
    Links,
    Scripts,
    Embeds,
    Anchors,
    Options,
    FormControls,
}

pub enum ListKind {
    Static(Vec<NodeId>),
    ChildNodes(NodeId),
}

pub struct NodeListData(pub ListKind);
pub struct CollectionData {
    pub root: NodeId,
    pub filter: Filter,
}
pub struct NamedNodeMapData(pub NodeId);
pub struct TokenListData {
    pub owner: NodeId,
    pub attr: &'static str,
}

thread_local! {
  static CACHE: RefCell<HashMap<(NodeId, String), ObjId>> = RefCell::new(HashMap::new());
}

fn cached<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    node: NodeId,
    key: &str,
    make: impl FnOnce() -> Backing,
    iface: &str,
) -> v8::Local<'s, v8::Object> {
    let existing = CACHE.with(|cache| cache.borrow().get(&(node, key.to_string())).copied());
    if let Some(id) = existing
        && let Some(wrapper) = host::wrapper(scope, id)
    {
        return wrapper;
    }
    let owner = host::node_obj(node);
    let realm = host::with(|host| host.objects[owner as usize].realm);
    let id = host::add_object(make(), realm);
    CACHE.with(|cache| cache.borrow_mut().insert((node, key.to_string()), id));
    host::create_wrapper(scope, id, iface)
}

pub fn child_nodes<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    node: NodeId,
) -> v8::Local<'s, v8::Object> {
    cached(
        scope,
        node,
        "childNodes",
        || Backing::Data(Box::new(NodeListData(ListKind::ChildNodes(node)))),
        "NodeList",
    )
}

pub fn static_node_list<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    nodes: Vec<NodeId>,
) -> v8::Local<'s, v8::Object> {
    let realm = host::realm_of_context(scope);
    host::wrap_new(
        scope,
        Backing::Data(Box::new(NodeListData(ListKind::Static(nodes)))),
        realm,
        "NodeList",
    )
}

pub fn live_collection<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    root: NodeId,
    filter: Filter,
) -> v8::Local<'s, v8::Object> {
    let key = format!("{filter:?}");
    let iface = if matches!(filter, Filter::FormControls) {
        "HTMLFormControlsCollection"
    } else if matches!(filter, Filter::Options) {
        "HTMLOptionsCollection"
    } else {
        "HTMLCollection"
    };
    cached(
        scope,
        root,
        &key,
        || Backing::Data(Box::new(CollectionData { root, filter })),
        iface,
    )
}

pub fn named_node_map<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    node: NodeId,
) -> v8::Local<'s, v8::Object> {
    cached(
        scope,
        node,
        "attributes",
        || Backing::Data(Box::new(NamedNodeMapData(node))),
        "NamedNodeMap",
    )
}

pub fn token_list<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    node: NodeId,
    attr: &'static str,
) -> v8::Local<'s, v8::Object> {
    cached(
        scope,
        node,
        attr,
        || Backing::Data(Box::new(TokenListData { owner: node, attr })),
        "DOMTokenList",
    )
}

fn matches_filter(dom: &Dom, root: NodeId, filter: &Filter, id: NodeId) -> bool {
    let node = dom.node(id);
    let Some(element) = node.element() else {
        return false;
    };
    let html = element.ns == Ns::Html;
    match filter {
        Filter::Children => node.parent == Some(root),
        Filter::Tag(name) => {
            if name == "*" {
                return true;
            }
            if html && dom.doc_data(node.doc).is_html {
                element.local == name.to_ascii_lowercase()
                    || dom.qualified_name(id) == name.to_ascii_lowercase()
            } else {
                dom.qualified_name(id) == *name
            }
        }
        Filter::TagNs(ns, name) => {
            (name == "*" || element.local == *name)
                && (ns.as_deref() == Some("*")
                    || ns.as_deref().filter(|ns| !ns.is_empty()) == element.ns.uri())
        }
        Filter::Class(classes) => {
            !classes.is_empty() && {
                let own = dom.class_names(id);
                classes.iter().all(|class| own.contains(class))
            }
        }
        Filter::Forms => html && element.local == "form",
        Filter::Images => html && element.local == "img",
        Filter::Links => {
            html && matches!(element.local.as_str(), "a" | "area") && dom.attr(id, "href").is_some()
        }
        Filter::Anchors => html && element.local == "a" && dom.attr(id, "name").is_some(),
        Filter::Scripts => html && element.local == "script",
        Filter::Embeds => html && element.local == "embed",
        Filter::Options => html && element.local == "option",
        Filter::FormControls => {
            html && matches!(
                element.local.as_str(),
                "button" | "fieldset" | "input" | "object" | "output" | "select" | "textarea"
            )
        }
    }
}

pub fn collection_items(dom: &Dom, data: &CollectionData) -> Vec<NodeId> {
    if matches!(data.filter, Filter::Children) {
        return dom.element_children(data.root);
    }
    dom.descendants(data.root)
        .into_iter()
        .filter(|id| matches_filter(dom, data.root, &data.filter, *id))
        .collect()
}

fn list_items(dom: &Dom, data: &NodeListData) -> Vec<NodeId> {
    match &data.0 {
        ListKind::Static(nodes) => nodes.clone(),
        ListKind::ChildNodes(node) => dom.children(*node),
    }
}

pub fn items(id: ObjId) -> Option<Vec<NodeId>> {
    host::with(|host| match &host.objects[id as usize].backing {
        Backing::Data(data) => {
            if let Some(list) = data.downcast_ref::<NodeListData>() {
                return Some(list_items(&host.dom, list));
            }
            if let Some(collection) = data.downcast_ref::<CollectionData>() {
                return Some(collection_items(&host.dom, collection));
            }
            if let Some(map) = data.downcast_ref::<NamedNodeMapData>() {
                let count = host
                    .dom
                    .node(map.0)
                    .element()
                    .map(|element| element.attrs.len())
                    .unwrap_or(0);
                return Some((0..count as u32).collect());
            }
            None
        }
        _ => None,
    })
}

fn attr_at<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    owner: NodeId,
    index: usize,
) -> Option<v8::Local<'s, v8::Value>> {
    let name = dom(|dom| {
        dom.node(owner)
            .element()
            .and_then(|element| element.attrs.get(index))
            .map(|attr| attr.qualified())
    })?;
    let attr = host::dom_mut(|dom| crate::impls::node::attr_node(dom, owner, &name))?;
    Some(host::wrap_node(scope, attr).into())
}

fn tokens(owner: NodeId, attr: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for token in dom(|dom| dom.attr(owner, attr).unwrap_or("").to_string()).split_ascii_whitespace()
    {
        if !out.iter().any(|existing| existing == token) {
            out.push(token.to_string());
        }
    }
    out
}

pub fn indexed<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    id: ObjId,
    index: u32,
) -> Option<v8::Local<'s, v8::Value>> {
    if let Some(owner) = host::data_ref::<NamedNodeMapData, _>(id, |map| map.0) {
        return attr_at(scope, owner, index as usize);
    }
    if let Some((owner, attr)) =
        host::data_ref::<TokenListData, _>(id, |list| (list.owner, list.attr))
    {
        let list = tokens(owner, attr);
        return list
            .get(index as usize)
            .map(|token| crate::bindings::v8_str(scope, token).into());
    }
    if let Some(value) = crate::impls::css::indexed(scope, id, index) {
        return value;
    }
    if let Some(value) = crate::impls::device::indexed(scope, id, index) {
        return value;
    }
    if let Some(value) = crate::impls::misc::indexed(scope, id, index) {
        return value;
    }
    let nodes = items(id)?;
    let node = *nodes.get(index as usize)?;
    Some(host::wrap_node(scope, node).into())
}

pub fn length_of(id: ObjId) -> Option<u32> {
    if let Some((owner, attr)) =
        host::data_ref::<TokenListData, _>(id, |list| (list.owner, list.attr))
    {
        return Some(tokens(owner, attr).len() as u32);
    }
    if let Some(length) = crate::impls::css::length(id) {
        return Some(length);
    }
    if let Some(length) = crate::impls::device::length(id) {
        return Some(length);
    }
    if let Some(length) = crate::impls::misc::length(id) {
        return Some(length);
    }
    items(id).map(|items| items.len() as u32)
}

h!(length(scope, args, rv) {
  let id = host::this_obj(scope, args)?;
  rv.set_uint32(length_of(id).unwrap_or(0));
  Ok(())
});

h!(item(scope, args, rv) {
  let id = host::this_obj(scope, args)?;
  let index = arg_f64(scope, args, 0)?;
  let index = if index.is_finite() && (0.0..4294967296.0).contains(&index) { index as u32 } else { u32::MAX };
  match indexed(scope, id, index) {
    Some(value) => rv.set(value),
    None => rv.set_null(),
  }
  Ok(())
});

h!(named_item(scope, args, rv) {
  let id = host::this_obj(scope, args)?;
  let name = arg_string(scope, args, 0)?;
  let found = items(id).and_then(|items| dom(|dom| items.into_iter().find(|node| dom.attr(*node, "id") == Some(name.as_str()) || dom.attr(*node, "name") == Some(name.as_str()))));
  set_node(scope, rv, found)
});

h!(map_get_named_item(scope, args, rv) {
  let id = host::this_obj(scope, args)?;
  let name = arg_string(scope, args, 0)?;
  let owner = host::data_ref::<NamedNodeMapData, _>(id, |map| map.0).ok_or(Throw::Type("Illegal invocation".into()))?;
  let attr = host::dom_mut(|dom| crate::impls::node::attr_node(dom, owner, &name.to_ascii_lowercase()));
  set_node(scope, rv, attr)
});

h!(token_contains(scope, args, rv) {
  let id = host::this_obj(scope, args)?;
  let token = arg_string(scope, args, 0)?;
  let (owner, attr) = host::data_ref::<TokenListData, _>(id, |list| (list.owner, list.attr)).ok_or(Throw::Type("Illegal invocation".into()))?;
  rv.set_bool(tokens(owner, attr).contains(&token));
  Ok(())
});

fn validate_token(token: &str, method: &str) -> Result<(), Throw> {
    if token.is_empty() {
        return Err(Throw::Dom(
            "SyntaxError",
            format!(
                "Failed to execute '{method}' on 'DOMTokenList': The token provided must not be empty."
            ),
        ));
    }
    if token
        .chars()
        .any(|character| character.is_ascii_whitespace())
    {
        return Err(Throw::Dom(
            "InvalidCharacterError",
            format!(
                "Failed to execute '{method}' on 'DOMTokenList': The token provided ('{token}') contains HTML space characters, which are not valid in tokens."
            ),
        ));
    }
    Ok(())
}

fn write_tokens<'s>(scope: &mut v8::PinScope<'s, '_>, owner: NodeId, attr: &str, list: &[String]) {
    crate::impls::node::set_attribute_now(scope, owner, attr, &list.join(" "));
}

h!(token_add(scope, args, rv) {
  let id = host::this_obj(scope, args)?;
  let (owner, attr) = host::data_ref::<TokenListData, _>(id, |list| (list.owner, list.attr)).ok_or(Throw::Type("Illegal invocation".into()))?;
  let mut list = tokens(owner, attr);
  for index in 0..args.length() {
    let token = arg_string(scope, args, index)?;
    validate_token(&token, "add")?;
    if !list.contains(&token) {
      list.push(token);
    }
  }
  write_tokens(scope, owner, attr, &list);
  Ok(())
});

h!(token_remove(scope, args, rv) {
  let id = host::this_obj(scope, args)?;
  let (owner, attr) = host::data_ref::<TokenListData, _>(id, |list| (list.owner, list.attr)).ok_or(Throw::Type("Illegal invocation".into()))?;
  let mut list = tokens(owner, attr);
  for index in 0..args.length() {
    let token = arg_string(scope, args, index)?;
    validate_token(&token, "remove")?;
    list.retain(|existing| *existing != token);
  }
  if dom(|dom| dom.attr(owner, attr).is_some()) {
    write_tokens(scope, owner, attr, &list);
  }
  Ok(())
});

h!(token_toggle(scope, args, rv) {
  let id = host::this_obj(scope, args)?;
  let (owner, attr) = host::data_ref::<TokenListData, _>(id, |list| (list.owner, list.attr)).ok_or(Throw::Type("Illegal invocation".into()))?;
  let token = arg_string(scope, args, 0)?;
  validate_token(&token, "toggle")?;
  let force = if args.length() > 1 && !args.get(1).is_undefined() { Some(arg_bool(scope, args, 1)) } else { None };
  let mut list = tokens(owner, attr);
  let present = list.contains(&token);
  let result = match (present, force) {
    (true, Some(true)) => true,
    (true, _) => {
      list.retain(|existing| *existing != token);
      false
    }
    (false, Some(false)) => false,
    (false, _) => {
      list.push(token);
      true
    }
  };
  write_tokens(scope, owner, attr, &list);
  rv.set_bool(result);
  Ok(())
});

h!(token_value(scope, args, rv) {
  let id = host::this_obj(scope, args)?;
  let (owner, attr) = host::data_ref::<TokenListData, _>(id, |list| (list.owner, list.attr)).ok_or(Throw::Type("Illegal invocation".into()))?;
  let value = dom(|dom| dom.attr(owner, attr).unwrap_or("").to_string());
  set_str(scope, rv, &value)
});

h!(token_set_value(scope, args, rv) {
  let id = host::this_obj(scope, args)?;
  let (owner, attr) = host::data_ref::<TokenListData, _>(id, |list| (list.owner, list.attr)).ok_or(Throw::Type("Illegal invocation".into()))?;
  let value = arg_string(scope, args, 0)?;
  crate::impls::node::set_attribute_now(scope, owner, attr, &value);
  Ok(())
});

h!(sandbox(scope, args, rv) {
  let node = host::this_node(scope, args)?;
  let list = token_list(scope, node, "sandbox");
  rv.set(list.into());
  Ok(())
});

h!(rel_list(scope, args, rv) {
  let node = host::this_node(scope, args)?;
  let list = token_list(scope, node, "rel");
  rv.set(list.into());
  Ok(())
});

h!(token_set_value_attr(scope, args, rv) {
  let node = host::this_node(scope, args)?;
  let value = arg_string(scope, args, 0)?;
  let name = member_name(args);
  crate::impls::node::set_attribute_now(scope, node, &name, &value);
  Ok(())
});

pub fn entries() -> Vec<Entry> {
    use Kind::*;
    vec![
        ("NodeList", "length", Get, length),
        ("NodeList", "item", Method, item),
        ("HTMLCollection", "length", Get, length),
        ("HTMLCollection", "item", Method, item),
        ("HTMLCollection", "namedItem", Method, named_item),
        ("NamedNodeMap", "length", Get, length),
        ("NamedNodeMap", "item", Method, item),
        ("NamedNodeMap", "getNamedItem", Method, map_get_named_item),
        ("StyleSheetList", "length", Get, length),
        ("StyleSheetList", "item", Method, item),
        ("CSSRuleList", "length", Get, length),
        ("CSSRuleList", "item", Method, item),
        ("HTMLIFrameElement", "sandbox", Get, sandbox),
        ("HTMLIFrameElement", "sandbox", Set, token_set_value_attr),
        ("HTMLLinkElement", "relList", Get, rel_list),
        ("DOMTokenList", "length", Get, length),
        ("DOMTokenList", "item", Method, item),
        ("DOMTokenList", "contains", Method, token_contains),
        ("DOMTokenList", "add", Method, token_add),
        ("DOMTokenList", "remove", Method, token_remove),
        ("DOMTokenList", "toggle", Method, token_toggle),
        ("DOMTokenList", "value", Get, token_value),
        ("DOMTokenList", "value", Set, token_set_value),
        ("DOMTokenList", "toString", Method, token_value),
    ]
}

pub fn indexed_getter<'s, 'i>(
    scope: &mut v8::PinScope<'s, 'i>,
    index: u32,
    args: v8::PropertyCallbackArguments<'s>,
    mut rv: v8::ReturnValue<v8::Value>,
) -> v8::Intercepted {
    let Some(id) = host::obj_id(scope, args.holder()) else {
        return v8::Intercepted::kNo;
    };
    match indexed(scope, id, index) {
        Some(value) => {
            rv.set(value);
            v8::Intercepted::kYes
        }
        None => v8::Intercepted::kNo,
    }
}

pub fn indexed_query<'s, 'i>(
    scope: &mut v8::PinScope<'s, 'i>,
    index: u32,
    args: v8::PropertyCallbackArguments<'s>,
    mut rv: v8::ReturnValue<v8::Integer>,
) -> v8::Intercepted {
    let Some(id) = host::obj_id(scope, args.holder()) else {
        return v8::Intercepted::kNo;
    };
    match length_of(id) {
        Some(length) if index < length => {
            rv.set_int32(
                (v8::PropertyAttribute::READ_ONLY | v8::PropertyAttribute::DONT_DELETE).as_u32()
                    as i32,
            );
            v8::Intercepted::kYes
        }
        _ => v8::Intercepted::kNo,
    }
}

pub fn indexed_enumerator<'s, 'i>(
    scope: &mut v8::PinScope<'s, 'i>,
    args: v8::PropertyCallbackArguments<'s>,
    mut rv: v8::ReturnValue<v8::Array>,
) {
    let Some(id) = host::obj_id(scope, args.holder()) else {
        return;
    };
    let length = length_of(id).unwrap_or(0);
    let values: Vec<v8::Local<v8::Value>> = (0..length)
        .map(|index| v8::Integer::new_from_unsigned(scope, index).into())
        .collect();
    let array = v8::Array::new_with_elements(scope, &values);
    rv.set(array);
}
