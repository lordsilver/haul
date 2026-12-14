use super::util::*;
use crate::bindings::{Kind, Throw, v8_str};
use crate::dom::{ObjId, RealmId};
use crate::h;
use crate::host::{self, Backing, RealmKind, with};
use crate::impls::Entry;
use crate::net::{self, Response};
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};

#[derive(Clone, Debug)]
pub enum Field {
    Num(f64),
    Text(String),
    Null,
    EmptyList,
}

#[derive(Clone)]
pub struct PerfEntry {
    pub name: String,
    pub kind: &'static str,
    pub start: f64,
    pub duration: f64,
    pub fields: Vec<(&'static str, Field)>,
    pub detail: Option<v8::Global<v8::Value>>,
}

#[derive(Default)]
struct Timeline {
    document_index: Option<usize>,
    first_transfer: usize,
    dom_content_loaded: Option<f64>,
    load: Option<f64>,
    resources: HashMap<usize, PerfEntry>,
    paints: Vec<PerfEntry>,
    long_frames: Vec<PerfEntry>,
    marks: Vec<PerfEntry>,
    measures: Vec<PerfEntry>,
}

thread_local! {
  static TIMELINES: RefCell<HashMap<RealmId, Timeline>> = RefCell::new(HashMap::new());
  static JITTER_SECRET: u32 = (host::now_epoch_ms() as u64 % 0x7fffffff) as u32;
  static FRAME_LOADS: RefCell<HashMap<String, f64>> = RefCell::new(HashMap::new());
  static WRAPPERS: RefCell<HashMap<(RealmId, String, String, u64), ObjId>> = RefCell::new(HashMap::new());
  static OBSERVERS: RefCell<Vec<ObjId>> = const { RefCell::new(Vec::new()) };
  static DELIVERY: RefCell<HashSet<RealmId>> = RefCell::new(HashSet::new());
}

const RESOURCE_FIELDS: [&str; 25] = [
    "initiatorType",
    "deliveryType",
    "nextHopProtocol",
    "renderBlockingStatus",
    "contentType",
    "workerStart",
    "redirectStart",
    "redirectEnd",
    "fetchStart",
    "domainLookupStart",
    "domainLookupEnd",
    "connectStart",
    "secureConnectionStart",
    "connectEnd",
    "requestStart",
    "responseStart",
    "firstInterimResponseStart",
    "finalResponseHeadersStart",
    "responseEnd",
    "transferSize",
    "encodedBodySize",
    "decodedBodySize",
    "responseStatus",
    "serverTiming",
    "contentEncoding",
];
const NAVIGATION_FIELDS: [&str; 14] = [
    "unloadEventStart",
    "unloadEventEnd",
    "domInteractive",
    "domContentLoadedEventStart",
    "domContentLoadedEventEnd",
    "domComplete",
    "loadEventStart",
    "loadEventEnd",
    "type",
    "redirectCount",
    "activationStart",
    "criticalCHRestart",
    "notRestoredReasons",
    "confidence",
];
const LONG_FRAME_FIELDS: [&str; 7] = [
    "renderStart",
    "styleAndLayoutStart",
    "blockingDuration",
    "firstUIEventTimestamp",
    "scripts",
    "paintTime",
    "presentationTime",
];
pub const SUPPORTED_TYPES: [&str; 13] = [
    "element",
    "event",
    "first-input",
    "largest-contentful-paint",
    "layout-shift",
    "long-animation-frame",
    "longtask",
    "mark",
    "measure",
    "navigation",
    "paint",
    "resource",
    "visibility-state",
];

fn mix(value: u32) -> u32 {
    let mut hash = value;
    hash = (hash ^ (hash >> 16)).wrapping_mul(0x85ebca6b);
    hash = (hash ^ (hash >> 13)).wrapping_mul(0xc2b2ae35);
    hash ^ (hash >> 16)
}

fn clamp_microseconds(microseconds: f64, resolution: f64) -> f64 {
    let interval = (microseconds / resolution).floor();
    let clamped = interval * resolution;
    let secret = JITTER_SECRET.with(|secret| *secret);
    let low = (interval as u64 & 0xffff_ffff) as u32;
    let high = ((interval as u64) >> 32) as u32;
    let share = mix(low ^ mix(high ^ secret)) as f64 / 4294967296.0;
    if microseconds >= clamped + resolution * share {
        clamped + resolution
    } else {
        clamped
    }
}

fn resolution(realm: RealmId) -> f64 {
    if crate::impls::window::cross_origin_isolated(realm) {
        5.0
    } else {
        100.0
    }
}

pub fn relative(realm: RealmId, host_ms: f64) -> f64 {
    let nav_start = with(|host| host.realms[realm as usize].nav_start);
    let step = resolution(realm);
    let origin = clamp_microseconds(nav_start * 1000.0, step) / 1000.0;
    (clamp_microseconds(host_ms * 1000.0, step) / 1000.0 - origin).max(0.0)
}

pub fn now(realm: RealmId) -> f64 {
    relative(realm, host::host_now())
}

fn timeline<R>(realm: RealmId, f: impl FnOnce(&mut Timeline) -> R) -> R {
    TIMELINES.with(|timelines| f(timelines.borrow_mut().entry(realm).or_default()))
}

pub fn mark_timing(realm: RealmId, name: &'static str) {
    let at = now(realm);
    timeline(realm, |timeline| match name {
        "domContentLoadedEventStart" => timeline.dom_content_loaded = Some(at),
        "loadEventStart" => timeline.load = Some(at),
        _ => {}
    });
    if name == "loadEventEnd" {
        let (kind, url) = with(|host| {
            (
                host.realms[realm as usize].kind,
                host.realms[realm as usize].url.clone(),
            )
        });
        if matches!(kind, RealmKind::Frame | RealmKind::Page) {
            let at = host::host_now();
            FRAME_LOADS.with(|loads| loads.borrow_mut().insert(url, at));
        }
        schedule_delivery(realm);
    }
}

pub fn document_response(realm: RealmId, _response: &Response) {
    let url = with(|host| host.realms[realm as usize].url.clone());
    let index = net::NET.with(|net| {
        net.borrow()
            .sent
            .iter()
            .rposition(|sent| sent.request.kind == "document" && sent.request.url == url)
    });
    let first = net::next_index();
    timeline(realm, |timeline| {
        timeline.document_index = index;
        timeline.first_transfer = index.map(|index| index + 1).unwrap_or(first);
    });
}

fn sent_copy(index: usize) -> Option<net::Sent> {
    net::NET.with(|net| {
        net.borrow().sent.get(index).map(|sent| net::Sent {
            request: sent.request.clone(),
            at: sent.at,
            finished_at: sent.finished_at,
            status: sent.status,
            response_bytes: sent.response_bytes,
            response: sent.response.clone(),
        })
    })
}

fn network_fields(
    transfer: Option<&net::Sent>,
    start: f64,
    end: f64,
    restricted: bool,
) -> Vec<(&'static str, Field)> {
    let response = transfer.and_then(|transfer| transfer.response.as_ref());
    let decoded = response.map(|response| response.decoded_size).unwrap_or(0) as f64;
    let encoded = response
        .map(|response| {
            if response.encoded_size > 0 {
                response.encoded_size as f64
            } else {
                decoded
            }
        })
        .unwrap_or(0.0);
    let request_start = end.min(start + (end - start) * 0.02);
    let response_start = request_start.max(end - (end - start) * 0.1);
    let protocol = if restricted {
        String::new()
    } else {
        response
            .map(|response| {
                if response.protocol.is_empty() {
                    "h2".to_string()
                } else {
                    response.protocol.clone()
                }
            })
            .unwrap_or_default()
    };
    let content_type = if restricted {
        String::new()
    } else {
        response
            .and_then(|response| response.header("content-type"))
            .map(|value| value.split(';').next().unwrap_or("").trim().to_string())
            .unwrap_or_default()
    };
    let zero_if = |value: f64| if restricted { 0.0 } else { value };
    vec![
        ("deliveryType", Field::Text(String::new())),
        ("nextHopProtocol", Field::Text(protocol)),
        ("renderBlockingStatus", Field::Text("non-blocking".into())),
        ("contentType", Field::Text(content_type)),
        ("workerStart", Field::Num(0.0)),
        ("redirectStart", Field::Num(0.0)),
        ("redirectEnd", Field::Num(0.0)),
        ("fetchStart", Field::Num(start)),
        ("domainLookupStart", Field::Num(zero_if(start))),
        ("domainLookupEnd", Field::Num(zero_if(start))),
        ("connectStart", Field::Num(zero_if(start))),
        (
            "secureConnectionStart",
            Field::Num(if transfer.is_some() && !restricted {
                start
            } else {
                0.0
            }),
        ),
        ("connectEnd", Field::Num(zero_if(start))),
        ("requestStart", Field::Num(zero_if(request_start))),
        ("responseStart", Field::Num(zero_if(response_start))),
        ("firstInterimResponseStart", Field::Num(0.0)),
        (
            "finalResponseHeadersStart",
            Field::Num(zero_if(response_start)),
        ),
        ("responseEnd", Field::Num(end)),
        (
            "transferSize",
            Field::Num(if transfer.is_some() && !restricted {
                encoded + 300.0
            } else {
                0.0
            }),
        ),
        (
            "encodedBodySize",
            Field::Num(if restricted { 0.0 } else { encoded }),
        ),
        (
            "decodedBodySize",
            Field::Num(if restricted { 0.0 } else { decoded }),
        ),
        (
            "responseStatus",
            Field::Num(if restricted {
                0.0
            } else {
                response
                    .map(|response| response.status as f64)
                    .unwrap_or(0.0)
            }),
        ),
        ("serverTiming", Field::EmptyList),
        (
            "contentEncoding",
            Field::Text(if restricted {
                String::new()
            } else {
                response
                    .and_then(|response| response.header("content-encoding"))
                    .unwrap_or("")
                    .to_string()
            }),
        ),
    ]
}

fn navigation_entry(realm: RealmId) -> PerfEntry {
    let (url, kind) = with(|host| {
        (
            host.realms[realm as usize].url.clone(),
            host.realms[realm as usize].kind,
        )
    });
    let (document_index, loaded, content_loaded) = timeline(realm, |timeline| {
        (
            timeline.document_index,
            timeline.load,
            timeline.dom_content_loaded,
        )
    });
    let transfer = document_index.and_then(sent_copy);
    let end = transfer
        .as_ref()
        .and_then(|transfer| transfer.finished_at)
        .map(|finished| relative(realm, finished))
        .unwrap_or(0.0);
    let mut fields = vec![("initiatorType", Field::Text("navigation".into()))];
    let mut network = network_fields(transfer.as_ref(), 0.0, end, false);
    if transfer.is_none() || kind == RealmKind::Blank {
        for (name, value) in network.iter_mut() {
            if matches!(*name, "secureConnectionStart" | "fetchStart") {
                *value = Field::Num(0.0);
            }
        }
    }
    fields.extend(network);
    let content_loaded = content_loaded.unwrap_or(0.0);
    let loaded = loaded.unwrap_or(0.0);
    fields.extend([
        ("unloadEventStart", Field::Num(0.0)),
        ("unloadEventEnd", Field::Num(0.0)),
        ("domInteractive", Field::Num(content_loaded)),
        ("domContentLoadedEventStart", Field::Num(content_loaded)),
        ("domContentLoadedEventEnd", Field::Num(content_loaded)),
        ("domComplete", Field::Num(loaded)),
        ("loadEventStart", Field::Num(loaded)),
        ("loadEventEnd", Field::Num(loaded)),
        ("type", Field::Text("navigate".into())),
        ("redirectCount", Field::Num(0.0)),
        ("activationStart", Field::Num(0.0)),
        ("criticalCHRestart", Field::Num(0.0)),
        ("notRestoredReasons", Field::Null),
        ("confidence", Field::Null),
    ]);
    PerfEntry {
        name: url,
        kind: "navigation",
        start: 0.0,
        duration: loaded,
        fields,
        detail: None,
    }
}

fn is_child_frame(realm: RealmId) -> bool {
    with(|host| host.realms[realm as usize].kind == RealmKind::Blank)
}

fn resource_entries(realm: RealmId) -> Vec<PerfEntry> {
    if is_child_frame(realm) {
        return Vec::new();
    }
    let (label, url, origin) = with(|host| {
        (
            host.realms[realm as usize].label,
            host.realms[realm as usize].url.clone(),
            host.realms[realm as usize].origin.clone(),
        )
    });
    let first = timeline(realm, |timeline| timeline.first_transfer);
    let count = net::NET.with(|net| net.borrow().sent.len());
    let mut out = Vec::new();
    for index in first..count {
        if let Some(existing) = timeline(realm, |timeline| timeline.resources.get(&index).cloned())
        {
            out.push(existing);
            continue;
        }
        let Some(sent) = sent_copy(index) else {
            continue;
        };
        let Some(finished) = sent.finished_at else {
            continue;
        };
        if sent.response.is_none()
            || sent.request.url.starts_with("blob:")
            || sent.request.url.starts_with("data:")
        {
            continue;
        }
        let embedded = sent.request.kind == "document"
            && sent.request.referrer.as_deref() == Some(url.as_str())
            && sent.request.url != url;
        if !embedded && (sent.request.context != label || sent.request.kind == "document") {
            continue;
        }
        let frame_loaded = if embedded {
            FRAME_LOADS.with(|loads| loads.borrow().get(&sent.request.url).copied())
        } else {
            None
        };
        if embedded && frame_loaded.is_none() {
            continue;
        }
        let start = relative(realm, sent.at);
        let end = relative(realm, frame_loaded.unwrap_or(finished)).max(start);
        let same_origin = crate::impls::window::origin_of(&sent.request.url) == origin;
        let allowed = same_origin
            || sent
                .response
                .as_ref()
                .and_then(|response| response.header("timing-allow-origin"))
                .map(|value| {
                    value
                        .split(',')
                        .any(|item| item.trim() == "*" || item.trim() == origin)
                })
                .unwrap_or(false);
        let initiator = if embedded {
            "iframe"
        } else {
            match sent.request.kind {
                "xhr" => "xmlhttprequest",
                "fetch" => "fetch",
                "script" => "script",
                "image" => "img",
                _ => "other",
            }
        };
        let mut fields = vec![("initiatorType", Field::Text(initiator.into()))];
        fields.extend(network_fields(Some(&sent), start, end, !allowed));
        let entry = PerfEntry {
            name: sent.request.url.clone(),
            kind: "resource",
            start,
            duration: end - start,
            fields,
            detail: None,
        };
        timeline(realm, |timeline| {
            timeline.resources.insert(index, entry.clone())
        });
        out.push(entry);
    }
    out
}

fn maybe_paint(realm: RealmId) {
    if is_child_frame(realm) {
        return;
    }
    let (painted, loaded, first) = timeline(realm, |timeline| {
        (
            !timeline.paints.is_empty(),
            timeline.load,
            timeline.first_transfer,
        )
    });
    if painted {
        return;
    }
    let Some(loaded) = loaded else { return };
    let label = with(|host| host.realms[realm as usize].label);
    let requested = net::NET.with(|net| {
        net.borrow()
            .sent
            .iter()
            .skip(first)
            .any(|sent| sent.request.context == label && sent.request.kind != "document")
    });
    let at = now(realm);
    if requested || at - loaded > 1000.0 {
        timeline(realm, |timeline| {
            for name in ["first-paint", "first-contentful-paint"] {
                timeline.paints.push(PerfEntry {
                    name: name.into(),
                    kind: "paint",
                    start: at,
                    duration: 0.0,
                    fields: vec![
                        ("paintTime", Field::Num(at)),
                        ("presentationTime", Field::Num(at)),
                    ],
                    detail: None,
                });
            }
        });
    }
}

pub fn long_task(start_host_ms: f64, end_host_ms: f64) {
    if end_host_ms - start_host_ms <= 54.0 {
        return;
    }
    let realms: Vec<RealmId> = with(|host| {
        host.realms
            .iter()
            .enumerate()
            .filter(|(_, realm)| {
                matches!(realm.kind, RealmKind::Page | RealmKind::Frame) && !realm.closed
            })
            .map(|(index, _)| index as RealmId)
            .collect()
    });
    for realm in realms {
        let start = relative(realm, start_host_ms);
        let end = relative(realm, end_host_ms);
        let duration = end - start;
        let entry = PerfEntry {
            name: "long-animation-frame".into(),
            kind: "long-animation-frame",
            start,
            duration,
            fields: vec![
                ("renderStart", Field::Num(end)),
                ("styleAndLayoutStart", Field::Num(end)),
                ("blockingDuration", Field::Num((duration - 50.0).max(0.0))),
                ("firstUIEventTimestamp", Field::Num(0.0)),
                ("scripts", Field::EmptyList),
                ("paintTime", Field::Num(end + 4.0)),
                ("presentationTime", Field::Num(end + 4.0)),
            ],
            detail: None,
        };
        timeline(realm, |timeline| timeline.long_frames.push(entry));
        schedule_delivery(realm);
    }
}

fn all_entries(realm: RealmId) -> Vec<PerfEntry> {
    maybe_paint(realm);
    let navigation = navigation_entry(realm);
    let visibility = PerfEntry {
        name: "visible".into(),
        kind: "visibility-state",
        start: 0.0,
        duration: 0.0,
        fields: Vec::new(),
        detail: None,
    };
    let resources = resource_entries(realm);
    let (paints, long_frames, marks, measures) = timeline(realm, |timeline| {
        (
            timeline.paints.clone(),
            timeline.long_frames.clone(),
            timeline.marks.clone(),
            timeline.measures.clone(),
        )
    });
    let groups = [
        vec![navigation],
        vec![visibility],
        resources,
        paints,
        long_frames,
        marks,
        measures,
    ];
    let mut flat: Vec<(f64, usize, usize, PerfEntry)> = Vec::new();
    for (group_index, group) in groups.into_iter().enumerate() {
        for (index, entry) in group.into_iter().enumerate() {
            flat.push((entry.start, group_index, index, entry));
        }
    }
    flat.sort_by(|left, right| {
        left.0
            .partial_cmp(&right.0)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then(left.1.cmp(&right.1))
            .then(left.2.cmp(&right.2))
    });
    flat.into_iter().map(|(_, _, _, entry)| entry).collect()
}

fn perf_realm<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    args: &v8::FunctionCallbackArguments<'s>,
) -> RealmId {
    host::this_obj(scope, args)
        .map(crate::impls::window::singleton_realm)
        .unwrap_or_else(|_| host::realm_of_context(scope))
}

fn entry_iface(kind: &str) -> &'static str {
    match kind {
        "mark" => "PerformanceMark",
        "measure" => "PerformanceMeasure",
        "navigation" => "PerformanceNavigationTiming",
        "resource" => "PerformanceResourceTiming",
        "paint" => "PerformancePaintTiming",
        "visibility-state" => "VisibilityStateEntry",
        "long-animation-frame" => "PerformanceLongAnimationFrameTiming",
        _ => "PerformanceEntry",
    }
}

fn entry_object<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    realm: RealmId,
    entry: &PerfEntry,
) -> v8::Local<'s, v8::Value> {
    let key = (
        realm,
        entry.kind.to_string(),
        entry.name.clone(),
        entry.start.to_bits(),
    );
    if entry.kind != "mark"
        && entry.kind != "measure"
        && let Some(id) = WRAPPERS.with(|wrappers| wrappers.borrow().get(&key).copied())
    {
        host::data_mut::<PerfEntry, _>(id, |stored| *stored = entry.clone());
        if let Some(wrapper) = host::wrapper(scope, id) {
            return wrapper.into();
        }
    }
    let object = host::wrap_new(
        scope,
        Backing::Data(Box::new(entry.clone())),
        realm,
        entry_iface(entry.kind),
    );
    if let Some(id) = host::obj_id(scope, object) {
        WRAPPERS.with(|wrappers| wrappers.borrow_mut().insert(key, id));
    }
    object.into()
}

fn entry_list<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    realm: RealmId,
    filter: impl Fn(&PerfEntry) -> bool,
) -> v8::Local<'s, v8::Array> {
    let entries: Vec<PerfEntry> = all_entries(realm)
        .into_iter()
        .filter(|entry| filter(entry))
        .collect();
    let values: Vec<v8::Local<v8::Value>> = entries
        .iter()
        .map(|entry| entry_object(scope, realm, entry))
        .collect();
    v8::Array::new_with_elements(scope, &values)
}

h!(now_method(scope, args, rv) {
  let realm = perf_realm(scope, args);
  rv.set_double(now(realm));
  Ok(())
});

fn origin_value(realm: RealmId) -> f64 {
    let (epoch, nav_start) = with(|host| (host.epoch_ms, host.realms[realm as usize].nav_start));
    clamp_microseconds((epoch + nav_start) * 1000.0, resolution(realm)) / 1000.0
}

h!(time_origin(scope, args, rv) {
  let realm = perf_realm(scope, args);
  rv.set_double(origin_value(realm));
  Ok(())
});

h!(get_entries(scope, args, rv) {
  let realm = perf_realm(scope, args);
  rv.set(entry_list(scope, realm, |_| true).into());
  Ok(())
});

h!(get_entries_by_type(scope, args, rv) {
  let realm = perf_realm(scope, args);
  need(args, 1, "getEntriesByType", "Performance")?;
  let kind = arg_string(scope, args, 0)?;
  rv.set(entry_list(scope, realm, |entry| entry.kind == kind).into());
  Ok(())
});

h!(get_entries_by_name(scope, args, rv) {
  let realm = perf_realm(scope, args);
  need(args, 1, "getEntriesByName", "Performance")?;
  let name = arg_string(scope, args, 0)?;
  let kind = if args.length() > 1 && !args.get(1).is_undefined() { Some(arg_string(scope, args, 1)?) } else { None };
  rv.set(entry_list(scope, realm, |entry| entry.name == name && kind.as_deref().map(|kind| kind == entry.kind).unwrap_or(true)).into());
  Ok(())
});

h!(mark(scope, args, rv) {
  let realm = perf_realm(scope, args);
  need(args, 1, "mark", "Performance")?;
  let name = arg_string(scope, args, 0)?;
  let start = dict_f64(scope, args.get(1), "startTime").unwrap_or_else(|| now(realm));
  let detail = dict_value(scope, args.get(1), "detail").map(|value| v8::Global::new(scope, value));
  let entry = PerfEntry { name, kind: "mark", start, duration: 0.0, fields: Vec::new(), detail };
  timeline(realm, |timeline| timeline.marks.push(entry.clone()));
  rv.set(entry_object(scope, realm, &entry));
  Ok(())
});

h!(measure(scope, args, rv) {
  let realm = perf_realm(scope, args);
  need(args, 1, "measure", "Performance")?;
  let name = arg_string(scope, args, 0)?;
  let mark_time = |name: &str| -> Result<f64, Throw> {
    timeline(realm, |timeline| timeline.marks.iter().rev().find(|mark| mark.name == name).map(|mark| mark.start)).ok_or_else(|| Throw::Dom("SyntaxError", format!("Failed to execute 'measure' on 'Performance': The mark '{name}' does not exist.")))
  };
  let second = args.get(1);
  let start_mark = if second.is_string() { Some(second.to_rust_string_lossy(scope)) } else { dict_string(scope, second, "start") };
  let end_mark = if args.get(2).is_string() { Some(arg_string(scope, args, 2)?) } else { dict_string(scope, second, "end") };
  let end = match end_mark {
    Some(mark) => match mark.parse::<f64>() {
      Ok(value) => value,
      Err(_) => mark_time(&mark)?,
    },
    None => now(realm),
  };
  let start = match start_mark {
    Some(mark) => match mark.parse::<f64>() {
      Ok(value) => value,
      Err(_) => mark_time(&mark)?,
    },
    None => 0.0,
  };
  let entry = PerfEntry { name, kind: "measure", start, duration: end - start, fields: Vec::new(), detail: None };
  timeline(realm, |timeline| timeline.measures.push(entry.clone()));
  rv.set(entry_object(scope, realm, &entry));
  Ok(())
});

h!(clear_marks(scope, args, rv) {
  let realm = perf_realm(scope, args);
  let name = if args.length() > 0 && !args.get(0).is_undefined() { Some(arg_string(scope, args, 0)?) } else { None };
  timeline(realm, |timeline| timeline.marks.retain(|mark| name.as_deref().map(|name| mark.name != name).unwrap_or(false)));
  Ok(())
});

h!(clear_measures(scope, args, rv) {
  let realm = perf_realm(scope, args);
  let name = if args.length() > 0 && !args.get(0).is_undefined() { Some(arg_string(scope, args, 0)?) } else { None };
  timeline(realm, |timeline| timeline.measures.retain(|measure| name.as_deref().map(|name| measure.name != name).unwrap_or(false)));
  Ok(())
});

h!(noop(scope, args, rv) {
  Ok(())
});

h!(performance_to_json(scope, args, rv) {
  let realm = perf_realm(scope, args);
  let object = v8::Object::new(scope);
  let origin = v8::Number::new(scope, origin_value(realm)).into();
  set_prop(scope, object, "timeOrigin", origin);
  rv.set(object.into());
  Ok(())
});

fn this_entry<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    args: &v8::FunctionCallbackArguments<'s>,
) -> Result<PerfEntry, Throw> {
    host::this_data::<PerfEntry, _>(scope, args, |entry| entry.clone())
}

fn field_value<'s>(scope: &mut v8::PinScope<'s, '_>, field: &Field) -> v8::Local<'s, v8::Value> {
    match field {
        Field::Num(value) => v8::Number::new(scope, *value).into(),
        Field::Text(text) => v8_str(scope, text).into(),
        Field::Null => v8::null(scope).into(),
        Field::EmptyList => {
            let array = v8::Array::new(scope, 0);
            array.set_integrity_level(scope, v8::IntegrityLevel::Frozen);
            array.into()
        }
    }
}

h!(entry_name(scope, args, rv) {
  let entry = this_entry(scope, args)?;
  set_str(scope, rv, &entry.name)
});

h!(entry_type(scope, args, rv) {
  let entry = this_entry(scope, args)?;
  set_str(scope, rv, entry.kind)
});

h!(entry_start(scope, args, rv) {
  rv.set_double(this_entry(scope, args)?.start);
  Ok(())
});

h!(entry_duration(scope, args, rv) {
  rv.set_double(this_entry(scope, args)?.duration);
  Ok(())
});

h!(entry_field(scope, args, rv) {
  let name = member_name(args);
  let entry = this_entry(scope, args)?;
  match entry.fields.iter().find(|(field, _)| *field == name) {
    Some((_, value)) => rv.set(field_value(scope, value)),
    None => rv.set_double(0.0),
  }
  Ok(())
});

h!(entry_detail(scope, args, rv) {
  let entry = this_entry(scope, args)?;
  match entry.detail {
    Some(detail) => rv.set(v8::Local::new(scope, &detail)),
    None => rv.set_null(),
  }
  Ok(())
});

h!(entry_to_json(scope, args, rv) {
  let entry = this_entry(scope, args)?;
  let object = v8::Object::new(scope);
  let name = v8_str(scope, &entry.name).into();
  set_prop(scope, object, "name", name);
  let kind = v8_str(scope, entry.kind).into();
  set_prop(scope, object, "entryType", kind);
  let start = v8::Number::new(scope, entry.start).into();
  set_prop(scope, object, "startTime", start);
  let duration = v8::Number::new(scope, entry.duration).into();
  set_prop(scope, object, "duration", duration);
  let order: Vec<&str> = match entry.kind {
    "navigation" => RESOURCE_FIELDS.iter().chain(NAVIGATION_FIELDS.iter()).copied().collect(),
    "resource" => RESOURCE_FIELDS.to_vec(),
    "long-animation-frame" => LONG_FRAME_FIELDS.to_vec(),
    "paint" => vec!["paintTime", "presentationTime"],
    _ => Vec::new(),
  };
  for name in order {
    if let Some((_, value)) = entry.fields.iter().find(|(field, _)| *field == name) {
      let value = field_value(scope, value);
      set_prop(scope, object, name, value);
    }
  }
  if matches!(entry.kind, "mark" | "measure") {
    let detail = match entry.detail {
      Some(detail) => v8::Local::new(scope, &detail),
      None => v8::null(scope).into(),
    };
    set_prop(scope, object, "detail", detail);
  }
  rv.set(object.into());
  Ok(())
});

h!(timing(scope, args, rv) {
  let realm = perf_realm(scope, args);
  let object = crate::impls::window::singleton(scope, realm, "timing", "PerformanceTiming", || Backing::Plain);
  rv.set(object.into());
  Ok(())
});

h!(navigation(scope, args, rv) {
  let realm = perf_realm(scope, args);
  let object = crate::impls::window::singleton(scope, realm, "perf-navigation", "PerformanceNavigation", || Backing::Plain);
  rv.set(object.into());
  Ok(())
});

h!(timing_value(scope, args, rv) {
  let realm = perf_realm(scope, args);
  let name = member_name(args);
  let navigation = navigation_entry(realm);
  let origin = with(|host| host.epoch_ms + host.realms[realm as usize].nav_start).floor();
  let field = |key: &str| navigation.fields.iter().find(|(field, _)| *field == key).and_then(|(_, value)| if let Field::Num(number) = value { Some(*number) } else { None });
  let value = match name.as_str() {
    "navigationStart" => origin,
    "unloadEventStart" | "unloadEventEnd" | "redirectStart" | "redirectEnd" => 0.0,
    "domLoading" => field("responseStart").map(|value| (origin + value).round()).unwrap_or(origin),
    other => match field(other) {
      Some(value) if value > 0.0 || other == "fetchStart" => (origin + value).round(),
      _ => 0.0,
    },
  };
  rv.set_double(value);
  Ok(())
});

h!(navigation_type(scope, args, rv) {
  rv.set_int32(0);
  Ok(())
});

pub struct HeapSample {
    pub total: f64,
    pub used: f64,
    pub limit: f64,
}

type HeapState = (f64, f64, f64, f64, f64);

thread_local! {
  static HEAP: RefCell<Option<HeapState>> = const { RefCell::new(None) };
}

fn heap_sample<'s>(scope: &mut v8::PinScope<'s, '_>, realm: RealmId) -> HeapSample {
    const RECORDED_TOTAL: f64 = 59174708.0;
    const RECORDED_USED: f64 = 24739308.0;
    let limit = crate::machine::value("jsHeapSizeLimit")
        .and_then(|value| value.as_f64())
        .unwrap_or(4395630592.0);
    let at = now(realm);
    let previous = HEAP.with(|heap| *heap.borrow());
    if let Some((sampled_at, _, _, total, used)) = previous
        && at - sampled_at < 50.0
    {
        return HeapSample { total, used, limit };
    }
    let statistics = scope.get_heap_statistics();
    let (heap_used, heap_total) = (
        statistics.used_heap_size() as f64,
        statistics.total_heap_size() as f64,
    );
    let (base_used, base_total) = previous
        .map(|(_, base_used, base_total, _, _)| (base_used, base_total))
        .unwrap_or((heap_used, heap_total));
    let used = (RECORDED_USED + heap_used - base_used).max(1048576.0);
    let total = (RECORDED_TOTAL + heap_total - base_total).max(used + 262144.0);
    HEAP.with(|heap| *heap.borrow_mut() = Some((at, base_used, base_total, total, used)));
    HeapSample { total, used, limit }
}

thread_local! {
  static MEMORY_TEMPLATE: RefCell<Option<v8::Global<v8::FunctionTemplate>>> = const { RefCell::new(None) };
}

fn memory_constructor<'s, 'i>(
    scope: &mut v8::PinScope<'s, 'i>,
    _args: v8::FunctionCallbackArguments<'s>,
    _rv: v8::ReturnValue<'s, v8::Value>,
) {
    crate::bindings::throw(scope, Throw::Type("Illegal constructor".into()));
}

fn memory_getter<'s, 'i>(
    scope: &mut v8::PinScope<'s, 'i>,
    args: v8::FunctionCallbackArguments<'s>,
    mut rv: v8::ReturnValue<'s, v8::Value>,
) {
    let name = args.data().to_rust_string_lossy(scope);
    let value = host::obj_id(scope, args.this()).and_then(|id| {
        host::data_ref::<HeapSample, _>(id, |sample| match name.as_str() {
            "totalJSHeapSize" => sample.total,
            "usedJSHeapSize" => sample.used,
            _ => sample.limit,
        })
    });
    match value {
        Some(value) => rv.set_double(value),
        None => crate::bindings::throw(scope, Throw::Type("Illegal invocation".into())),
    }
}

fn memory_template<'s>(scope: &mut v8::PinScope<'s, '_>) -> v8::Local<'s, v8::FunctionTemplate> {
    if let Some(existing) = MEMORY_TEMPLATE.with(|template| {
        template
            .borrow()
            .as_ref()
            .map(|global| v8::Local::new(scope, global))
    }) {
        return existing;
    }
    let template = v8::FunctionTemplate::builder(memory_constructor)
        .length(0)
        .build(scope);
    template.set_class_name(v8_str(scope, "MemoryInfo"));
    template
        .instance_template(scope)
        .set_internal_field_count(1);
    let signature = v8::Signature::new(scope, template);
    let prototype = template.prototype_template(scope);
    for name in ["totalJSHeapSize", "usedJSHeapSize", "jsHeapSizeLimit"] {
        let data = v8_str(scope, name);
        let getter = v8::FunctionTemplate::builder(memory_getter)
            .data(data.into())
            .length(0)
            .signature(signature)
            .constructor_behavior(v8::ConstructorBehavior::Throw)
            .side_effect_type(v8::SideEffectType::HasNoSideEffect)
            .build(scope);
        getter.set_class_name(v8_str(scope, &format!("get {name}")));
        prototype.set_accessor_property(
            v8_str(scope, name).into(),
            Some(getter),
            None,
            v8::PropertyAttribute::NONE,
        );
    }
    let tag_key = v8::Symbol::get_to_string_tag(scope);
    prototype.set_with_attr(
        tag_key.into(),
        v8_str(scope, "MemoryInfo").into(),
        v8::PropertyAttribute::READ_ONLY | v8::PropertyAttribute::DONT_ENUM,
    );
    let global = v8::Global::new(scope, template);
    MEMORY_TEMPLATE.with(|stored| *stored.borrow_mut() = Some(global));
    template
}

h!(memory(scope, args, rv) {
  let realm = perf_realm(scope, args);
  let sample = heap_sample(scope, realm);
  let template = memory_template(scope);
  let context = host::context_of(scope, realm);
  let object = {
    let scope = &mut v8::ContextScope::new(scope, context);
    template.instance_template(scope).new_instance(scope).ok_or(Throw::Pending)?
  };
  let id = host::add_object(Backing::Data(Box::new(sample)), realm);
  let field = v8::Integer::new(scope, id as i32);
  object.set_internal_field(0, field.into());
  let global = v8::Global::new(scope, object);
  with(|host| host.objects[id as usize].wrapper = Some(global));
  rv.set(object.into());
  Ok(())
});

h!(memory_value(scope, args, rv) {
  let name = member_name(args);
  let value = host::this_data::<HeapSample, _>(scope, args, |sample| match name.as_str() {
    "totalJSHeapSize" => sample.total,
    "usedJSHeapSize" => sample.used,
    _ => sample.limit,
  })?;
  rv.set_double(value);
  Ok(())
});

pub struct ObserverState {
    pub callback: v8::Global<v8::Value>,
    pub types: Vec<String>,
    pub seen: HashSet<(String, String, u64)>,
    pub queue: Vec<PerfEntry>,
    pub realm: RealmId,
}

pub struct EntryList(pub Vec<PerfEntry>);

fn entry_key(entry: &PerfEntry) -> (String, String, u64) {
    (
        entry.kind.to_string(),
        entry.name.clone(),
        entry.start.to_bits(),
    )
}

pub fn schedule_delivery(realm: RealmId) {
    if OBSERVERS.with(|observers| observers.borrow().is_empty()) {
        return;
    }
    if !DELIVERY.with(|delivery| delivery.borrow_mut().insert(realm)) {
        return;
    }
    host::queue_task(realm, Box::new(move |scope| deliver(scope, realm)));
}

pub fn transfer_finished() {
    let realms: Vec<RealmId> = with(|host| (0..host.realms.len() as RealmId).collect());
    for realm in realms {
        schedule_delivery(realm);
    }
}

fn deliver<'s>(scope: &mut v8::PinScope<'s, '_>, realm: RealmId) {
    DELIVERY.with(|delivery| delivery.borrow_mut().remove(&realm));
    let loaded = crate::impls::scripts::is_loaded(realm);
    let entries = all_entries(realm);
    let observers = OBSERVERS.with(|observers| observers.borrow().clone());
    for observer in observers {
        let ready = host::data_mut::<ObserverState, _>(observer, |state| {
            if state.realm != realm {
                return None;
            }
            for entry in &entries {
                let key = entry_key(entry);
                if !state.types.iter().any(|kind| kind == entry.kind)
                    || state.seen.contains(&key)
                    || (entry.kind == "navigation" && !loaded)
                {
                    continue;
                }
                state.seen.insert(key);
                state.queue.push(entry.clone());
            }
            if state.queue.is_empty() {
                return None;
            }
            Some((
                v8::Global::clone(&state.callback),
                std::mem::take(&mut state.queue),
            ))
        })
        .flatten();
        let Some((callback, batch)) = ready else {
            continue;
        };
        let list = host::wrap_new(
            scope,
            Backing::Data(Box::new(EntryList(batch))),
            realm,
            "PerformanceObserverEntryList",
        );
        let this = crate::impls::events::obj_value(scope, observer);
        let callback = v8::Local::new(scope, &callback);
        call_function(
            scope,
            callback,
            this,
            &[list.into(), this],
            "performance observer",
        );
    }
}

h!(observer_constructor(scope, args, rv) {
  if args.length() == 0 {
    return Err(Throw::Type("Failed to construct 'PerformanceObserver': 1 argument required, but only 0 present.".into()));
  }
  let callback = args.get(0);
  if !callback.is_function() {
    return Err(Throw::Type("Failed to construct 'PerformanceObserver': parameter 1 is not of type 'Function'.".into()));
  }
  let realm = host::realm_of_context(scope);
  let state = ObserverState { callback: v8::Global::new(scope, callback), types: Vec::new(), seen: HashSet::new(), queue: Vec::new(), realm };
  host::adopt_this(scope, args.this(), Backing::Data(Box::new(state)));
  Ok(())
});

h!(observer_observe(scope, args, rv) {
  let id = host::this_obj(scope, args)?;
  let options = args.get(0);
  let single = dict_string(scope, options, "type");
  let several: Option<Vec<String>> = dict_value(scope, options, "entryTypes").and_then(|value| v8::Local::<v8::Array>::try_from(value).ok()).map(|array| (0..array.length()).filter_map(|index| array.get_index(scope, index)).map(|value| value.to_rust_string_lossy(scope)).collect());
  if single.is_some() == several.is_some() {
    return Err(Throw::Type("Failed to execute 'observe' on 'PerformanceObserver': An observe() call must include either entryTypes or type arguments.".into()));
  }
  let buffered = single.is_some() && dict_bool(scope, options, "buffered").unwrap_or(false);
  let wanted: Vec<String> = several.unwrap_or_else(|| vec![single.clone().unwrap()]).into_iter().filter(|kind| SUPPORTED_TYPES.contains(&kind.as_str())).collect();
  if wanted.is_empty() {
    return Ok(());
  }
  let realm = host::data_ref::<ObserverState, _>(id, |state| state.realm).unwrap_or(0);
  let loaded = crate::impls::scripts::is_loaded(realm);
  let entries = all_entries(realm);
  host::data_mut::<ObserverState, _>(id, |state| {
    for entry in &entries {
      if !wanted.iter().any(|kind| kind == entry.kind) || state.types.iter().any(|kind| kind == entry.kind) || buffered || (entry.kind == "navigation" && !loaded) {
        continue;
      }
      state.seen.insert(entry_key(entry));
    }
    for kind in &wanted {
      if !state.types.contains(kind) {
        state.types.push(kind.clone());
      }
    }
  });
  OBSERVERS.with(|observers| {
    let mut observers = observers.borrow_mut();
    if !observers.contains(&id) {
      observers.push(id);
    }
  });
  schedule_delivery(realm);
  Ok(())
});

h!(observer_disconnect(scope, args, rv) {
  let id = host::this_obj(scope, args)?;
  host::data_mut::<ObserverState, _>(id, |state| {
    state.types.clear();
    state.queue.clear();
  });
  OBSERVERS.with(|observers| observers.borrow_mut().retain(|observer| *observer != id));
  Ok(())
});

h!(observer_take_records(scope, args, rv) {
  let id = host::this_obj(scope, args)?;
  let realm = host::realm_of_context(scope);
  let batch = host::data_mut::<ObserverState, _>(id, |state| std::mem::take(&mut state.queue)).unwrap_or_default();
  let values: Vec<v8::Local<v8::Value>> = batch.iter().map(|entry| entry_object(scope, realm, entry)).collect();
  rv.set(v8::Array::new_with_elements(scope, &values).into());
  Ok(())
});

h!(observer_supported_types(scope, args, rv) {
  let types: Vec<String> = SUPPORTED_TYPES.iter().map(|kind| kind.to_string()).collect();
  let array = string_array(scope, &types);
  array.set_integrity_level(scope, v8::IntegrityLevel::Frozen);
  rv.set(array.into());
  Ok(())
});

fn list_entries<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    args: &v8::FunctionCallbackArguments<'s>,
    filter: impl Fn(&PerfEntry) -> bool,
) -> Result<v8::Local<'s, v8::Array>, Throw> {
    let realm = host::realm_of_context(scope);
    let entries = host::this_data::<EntryList, _>(scope, args, |list| {
        list.0
            .iter()
            .filter(|entry| filter(entry))
            .cloned()
            .collect::<Vec<_>>()
    })?;
    let values: Vec<v8::Local<v8::Value>> = entries
        .iter()
        .map(|entry| entry_object(scope, realm, entry))
        .collect();
    Ok(v8::Array::new_with_elements(scope, &values))
}

h!(list_get_entries(scope, args, rv) {
  let array = list_entries(scope, args, |_| true)?;
  rv.set(array.into());
  Ok(())
});

h!(list_get_entries_by_type(scope, args, rv) {
  let kind = arg_string(scope, args, 0)?;
  let array = list_entries(scope, args, |entry| entry.kind == kind)?;
  rv.set(array.into());
  Ok(())
});

h!(list_get_entries_by_name(scope, args, rv) {
  let name = arg_string(scope, args, 0)?;
  let array = list_entries(scope, args, |entry| entry.name == name)?;
  rv.set(array.into());
  Ok(())
});

pub fn entries() -> Vec<Entry> {
    use Kind::*;
    let mut out: Vec<Entry> = vec![
        ("Performance", "now", Method, now_method),
        ("Performance", "timeOrigin", Get, time_origin),
        ("Performance", "getEntries", Method, get_entries),
        (
            "Performance",
            "getEntriesByType",
            Method,
            get_entries_by_type,
        ),
        (
            "Performance",
            "getEntriesByName",
            Method,
            get_entries_by_name,
        ),
        ("Performance", "mark", Method, mark),
        ("Performance", "measure", Method, measure),
        ("Performance", "clearMarks", Method, clear_marks),
        ("Performance", "clearMeasures", Method, clear_measures),
        ("Performance", "clearResourceTimings", Method, noop),
        ("Performance", "setResourceTimingBufferSize", Method, noop),
        ("Performance", "toJSON", Method, performance_to_json),
        ("Performance", "timing", Get, timing),
        ("Performance", "navigation", Get, navigation),
        ("Performance", "memory", Get, memory),
        ("PerformanceEntry", "name", Get, entry_name),
        ("PerformanceEntry", "entryType", Get, entry_type),
        ("PerformanceEntry", "startTime", Get, entry_start),
        ("PerformanceEntry", "duration", Get, entry_duration),
        ("PerformanceEntry", "toJSON", Method, entry_to_json),
        ("PerformanceResourceTiming", "toJSON", Method, entry_to_json),
        (
            "PerformanceNavigationTiming",
            "toJSON",
            Method,
            entry_to_json,
        ),
        ("PerformanceMark", "detail", Get, entry_detail),
        ("PerformanceMeasure", "detail", Get, entry_detail),
        ("PerformanceNavigation", "type", Get, navigation_type),
        (
            "PerformanceNavigation",
            "redirectCount",
            Get,
            navigation_type,
        ),
        (
            "PerformanceObserver",
            "constructor",
            Construct,
            observer_constructor,
        ),
        ("PerformanceObserver", "observe", Method, observer_observe),
        (
            "PerformanceObserver",
            "disconnect",
            Method,
            observer_disconnect,
        ),
        (
            "PerformanceObserver",
            "takeRecords",
            Method,
            observer_take_records,
        ),
        (
            "PerformanceObserver",
            "supportedEntryTypes",
            StaticGet,
            observer_supported_types,
        ),
        (
            "PerformanceObserverEntryList",
            "getEntries",
            Method,
            list_get_entries,
        ),
        (
            "PerformanceObserverEntryList",
            "getEntriesByType",
            Method,
            list_get_entries_by_type,
        ),
        (
            "PerformanceObserverEntryList",
            "getEntriesByName",
            Method,
            list_get_entries_by_name,
        ),
    ];
    for name in [
        "navigationStart",
        "unloadEventStart",
        "unloadEventEnd",
        "redirectStart",
        "redirectEnd",
        "fetchStart",
        "domainLookupStart",
        "domainLookupEnd",
        "connectStart",
        "connectEnd",
        "secureConnectionStart",
        "requestStart",
        "responseStart",
        "responseEnd",
        "domLoading",
        "domInteractive",
        "domContentLoadedEventStart",
        "domContentLoadedEventEnd",
        "domComplete",
        "loadEventStart",
        "loadEventEnd",
    ] {
        out.push(("PerformanceTiming", name, Get, timing_value));
    }
    for name in RESOURCE_FIELDS {
        out.push(("PerformanceResourceTiming", name, Get, entry_field));
    }
    for name in NAVIGATION_FIELDS {
        out.push(("PerformanceNavigationTiming", name, Get, entry_field));
    }
    for name in LONG_FRAME_FIELDS {
        out.push((
            "PerformanceLongAnimationFrameTiming",
            name,
            Get,
            entry_field,
        ));
    }
    for name in ["paintTime", "presentationTime"] {
        out.push(("PerformancePaintTiming", name, Get, entry_field));
    }
    for name in ["totalJSHeapSize", "usedJSHeapSize", "jsHeapSizeLimit"] {
        out.push(("MemoryInfo", name, Get, memory_value));
    }
    out
}
