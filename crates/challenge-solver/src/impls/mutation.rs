use super::util::*;
use crate::bindings::{Kind, Throw};
use crate::dom::{Mutation, NodeId, ObjId};
use crate::h;
use crate::host::{self, Backing, dom, with};
use crate::impls::Entry;
use std::cell::RefCell;

#[derive(Clone, Default)]
pub struct Options {
    pub child_list: bool,
    pub attributes: bool,
    pub character_data: bool,
    pub subtree: bool,
    pub attribute_old_value: bool,
    pub character_data_old_value: bool,
    pub attribute_filter: Option<Vec<String>>,
}

pub struct Record {
    pub kind: &'static str,
    pub target: NodeId,
    pub added: Vec<NodeId>,
    pub removed: Vec<NodeId>,
    pub previous: Option<NodeId>,
    pub next: Option<NodeId>,
    pub attribute: Option<String>,
    pub old_value: Option<String>,
}

pub struct ObserverData {
    pub callback: v8::Global<v8::Value>,
    pub targets: Vec<(NodeId, Options)>,
    pub records: Vec<Record>,
}

thread_local! {
  static OBSERVERS: RefCell<Vec<ObjId>> = const { RefCell::new(Vec::new()) };
  static SCHEDULED: RefCell<bool> = const { RefCell::new(false) };
}

h!(observer_constructor(scope, args, rv) {
  need(args, 1, "", "MutationObserver").map_err(|_| Throw::Type("Failed to construct 'MutationObserver': 1 argument required, but only 0 present.".into()))?;
  let callback = args.get(0);
  if !callback.is_function() {
    return Err(Throw::Type("Failed to construct 'MutationObserver': parameter 1 is not of type 'Function'.".into()));
  }
  let data = ObserverData { callback: v8::Global::new(scope, callback), targets: Vec::new(), records: Vec::new() };
  let id = host::adopt_this(scope, args.this(), Backing::Data(Box::new(data)));
  OBSERVERS.with(|observers| observers.borrow_mut().push(id));
  Ok(())
});

h!(observe(scope, args, rv) {
  let id = host::this_obj(scope, args)?;
  need(args, 1, "observe", "MutationObserver")?;
  let target = arg_node(scope, args, 0, "observe", "MutationObserver")?;
  let init = args.get(1);
  let attribute_filter = dict_value(scope, init, "attributeFilter").and_then(|value| v8::Local::<v8::Array>::try_from(value).ok()).map(|array| (0..array.length()).filter_map(|index| array.get_index(scope, index)).map(|value| value.to_rust_string_lossy(scope)).collect::<Vec<_>>());
  let attribute_old_value = dict_bool(scope, init, "attributeOldValue");
  let character_data_old_value = dict_bool(scope, init, "characterDataOldValue");
  let mut options = Options {
    child_list: dict_bool(scope, init, "childList").unwrap_or(false),
    attributes: dict_bool(scope, init, "attributes").unwrap_or(false),
    character_data: dict_bool(scope, init, "characterData").unwrap_or(false),
    subtree: dict_bool(scope, init, "subtree").unwrap_or(false),
    attribute_old_value: attribute_old_value.unwrap_or(false),
    character_data_old_value: character_data_old_value.unwrap_or(false),
    attribute_filter: attribute_filter.clone(),
  };
  if dict_value(scope, init, "attributes").is_none() && (attribute_old_value.is_some() || attribute_filter.is_some()) {
    options.attributes = true;
  }
  if dict_value(scope, init, "characterData").is_none() && character_data_old_value.is_some() {
    options.character_data = true;
  }
  if !options.child_list && !options.attributes && !options.character_data {
    return Err(Throw::Type("Failed to execute 'observe' on 'MutationObserver': The options object must set at least one of 'attributes', 'characterData', or 'childList' to true.".into()));
  }
  host::data_mut::<ObserverData, _>(id, |data| {
    data.targets.retain(|(existing, _)| *existing != target);
    data.targets.push((target, options));
  });
  Ok(())
});

h!(disconnect(scope, args, rv) {
  let id = host::this_obj(scope, args)?;
  host::data_mut::<ObserverData, _>(id, |data| {
    data.targets.clear();
    data.records.clear();
  });
  Ok(())
});

fn record_objects<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    records: Vec<Record>,
) -> v8::Local<'s, v8::Array> {
    let realm = host::realm_of_context(scope);
    let values: Vec<v8::Local<v8::Value>> = records
        .into_iter()
        .map(|record| {
            host::wrap_new(
                scope,
                Backing::Data(Box::new(record)),
                realm,
                "MutationRecord",
            )
            .into()
        })
        .collect();
    v8::Array::new_with_elements(scope, &values)
}

h!(take_records(scope, args, rv) {
  let id = host::this_obj(scope, args)?;
  let records = host::data_mut::<ObserverData, _>(id, |data| std::mem::take(&mut data.records)).unwrap_or_default();
  rv.set(record_objects(scope, records).into());
  Ok(())
});

fn interested(
    dom: &crate::dom::Dom,
    target: NodeId,
    registration: NodeId,
    options: &Options,
) -> bool {
    target == registration || (options.subtree && dom.is_ancestor(registration, target))
}

pub fn collect<'s>(scope: &mut v8::PinScope<'s, '_>) {
    let mutations = with(|host| std::mem::take(&mut host.dom.mutations));
    if mutations.is_empty() {
        return;
    }
    let observers = OBSERVERS.with(|observers| observers.borrow().clone());
    if observers.is_empty() {
        return;
    }
    let mut queued = false;
    for observer in observers {
        let registrations =
            host::data_ref::<ObserverData, _>(observer, |data| data.targets.clone())
                .unwrap_or_default();
        if registrations.is_empty() {
            continue;
        }
        let mut records = Vec::new();
        dom(|dom| {
            for mutation in &mutations {
                match mutation {
                    Mutation::ChildList {
                        target,
                        added,
                        removed,
                        previous,
                        next,
                    } => {
                        if registrations.iter().any(|(registration, options)| {
                            options.child_list && interested(dom, *target, *registration, options)
                        }) {
                            records.push(Record {
                                kind: "childList",
                                target: *target,
                                added: added.clone(),
                                removed: removed.clone(),
                                previous: *previous,
                                next: *next,
                                attribute: None,
                                old_value: None,
                            });
                        }
                    }
                    Mutation::Attributes { target, name, old } => {
                        let matching = registrations.iter().find(|(registration, options)| {
                            options.attributes
                                && interested(dom, *target, *registration, options)
                                && options
                                    .attribute_filter
                                    .as_ref()
                                    .map(|filter| filter.contains(name))
                                    .unwrap_or(true)
                        });
                        if let Some((_, options)) = matching {
                            records.push(Record {
                                kind: "attributes",
                                target: *target,
                                added: Vec::new(),
                                removed: Vec::new(),
                                previous: None,
                                next: None,
                                attribute: Some(name.clone()),
                                old_value: if options.attribute_old_value {
                                    old.clone()
                                } else {
                                    None
                                },
                            });
                        }
                    }
                    Mutation::CharacterData { target, old } => {
                        let matching = registrations.iter().find(|(registration, options)| {
                            options.character_data
                                && interested(dom, *target, *registration, options)
                        });
                        if let Some((_, options)) = matching {
                            records.push(Record {
                                kind: "characterData",
                                target: *target,
                                added: Vec::new(),
                                removed: Vec::new(),
                                previous: None,
                                next: None,
                                attribute: None,
                                old_value: if options.character_data_old_value {
                                    Some(old.clone())
                                } else {
                                    None
                                },
                            });
                        }
                    }
                }
            }
        });
        if !records.is_empty() {
            queued = true;
            host::data_mut::<ObserverData, _>(observer, |data| data.records.extend(records));
        }
    }
    if queued && !SCHEDULED.with(|scheduled| *scheduled.borrow()) {
        SCHEDULED.with(|scheduled| *scheduled.borrow_mut() = true);
        if let Some(function) = v8::Function::new(scope, notify) {
            scope.enqueue_microtask(function);
        }
    }
}

fn notify<'s, 'i>(
    scope: &mut v8::PinScope<'s, 'i>,
    _args: v8::FunctionCallbackArguments<'s>,
    _rv: v8::ReturnValue,
) {
    SCHEDULED.with(|scheduled| *scheduled.borrow_mut() = false);
    let observers = OBSERVERS.with(|observers| observers.borrow().clone());
    for observer in observers {
        let Some((callback, records)) = host::data_mut::<ObserverData, _>(observer, |data| {
            (
                v8::Global::clone(&data.callback),
                std::mem::take(&mut data.records),
            )
        }) else {
            continue;
        };
        if records.is_empty() {
            continue;
        }
        let realm = with(|host| host.objects[observer as usize].realm);
        let context = host::context_of(scope, realm);
        let scope = &mut v8::ContextScope::new(scope, context);
        let list = record_objects(scope, records);
        let this = crate::impls::events::obj_value(scope, observer);
        let callback = v8::Local::new(scope, &callback);
        call_function(
            scope,
            callback,
            this,
            &[list.into(), this],
            "mutation observer",
        );
    }
}

fn this_record<'s, R>(
    scope: &mut v8::PinScope<'s, '_>,
    args: &v8::FunctionCallbackArguments<'s>,
    f: impl FnOnce(&Record) -> R,
) -> Result<R, Throw> {
    let id = host::this_obj(scope, args)?;
    host::data_ref::<Record, _>(id, f).ok_or(Throw::Type("Illegal invocation".into()))
}

h!(record_type(scope, args, rv) {
  let kind = this_record(scope, args, |record| record.kind)?;
  set_str(scope, rv, kind)
});

h!(record_target(scope, args, rv) {
  let target = this_record(scope, args, |record| record.target)?;
  set_node(scope, rv, Some(target))
});

h!(record_added(scope, args, rv) {
  let nodes = this_record(scope, args, |record| record.added.clone())?;
  let list = crate::impls::collections::static_node_list(scope, nodes);
  rv.set(list.into());
  Ok(())
});

h!(record_removed(scope, args, rv) {
  let nodes = this_record(scope, args, |record| record.removed.clone())?;
  let list = crate::impls::collections::static_node_list(scope, nodes);
  rv.set(list.into());
  Ok(())
});

h!(record_previous(scope, args, rv) {
  let node = this_record(scope, args, |record| record.previous)?;
  set_node(scope, rv, node)
});

h!(record_next(scope, args, rv) {
  let node = this_record(scope, args, |record| record.next)?;
  set_node(scope, rv, node)
});

h!(record_attribute(scope, args, rv) {
  let name = this_record(scope, args, |record| record.attribute.clone())?;
  set_opt_str(scope, rv, name.as_deref())
});

h!(record_namespace(scope, args, rv) {
  rv.set_null();
  Ok(())
});

h!(record_old_value(scope, args, rv) {
  let value = this_record(scope, args, |record| record.old_value.clone())?;
  set_opt_str(scope, rv, value.as_deref())
});

pub fn entries() -> Vec<Entry> {
    use Kind::*;
    vec![
        (
            "MutationObserver",
            "constructor",
            Construct,
            observer_constructor,
        ),
        ("MutationObserver", "observe", Method, observe),
        ("MutationObserver", "disconnect", Method, disconnect),
        ("MutationObserver", "takeRecords", Method, take_records),
        ("MutationRecord", "type", Get, record_type),
        ("MutationRecord", "target", Get, record_target),
        ("MutationRecord", "addedNodes", Get, record_added),
        ("MutationRecord", "removedNodes", Get, record_removed),
        ("MutationRecord", "previousSibling", Get, record_previous),
        ("MutationRecord", "nextSibling", Get, record_next),
        ("MutationRecord", "attributeName", Get, record_attribute),
        (
            "MutationRecord",
            "attributeNamespace",
            Get,
            record_namespace,
        ),
        ("MutationRecord", "oldValue", Get, record_old_value),
    ]
}
