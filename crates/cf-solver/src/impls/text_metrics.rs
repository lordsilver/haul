use super::canvas::{
    as_object, dict_member, font_pixel_size, graphemes, has_emoji, js_round, js_trim, number_of,
    pristine_number, recorded_text, resolved, string_of, to_uint32,
};
use super::util::*;
use crate::bindings::{Kind, Throw};
use crate::dom::{NodeId, Ns, ObjId};
use crate::h;
use crate::host::{self, Backing, Timer, dom, with};
use crate::impls::Entry;
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};

const RECORDED_ORDER: [&str; 12] = [
    "width",
    "actualBoundingBoxLeft",
    "actualBoundingBoxRight",
    "actualBoundingBoxAscent",
    "actualBoundingBoxDescent",
    "fontBoundingBoxAscent",
    "fontBoundingBoxDescent",
    "emHeightAscent",
    "emHeightDescent",
    "hangingBaseline",
    "alphabeticBaseline",
    "ideographicBaseline",
];

pub struct TextMetricsData(pub [Option<f64>; 12]);

pub fn measure_text<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    font: &str,
    text: &str,
) -> v8::Local<'s, v8::Object> {
    let known = recorded_text(font, text);
    let size = font_pixel_size(font);
    let width = known
        .and_then(|values| values.first().copied().flatten())
        .unwrap_or(text.encode_utf16().count() as f64 * size * 0.5);
    let estimate = [
        Some(width),
        Some(0.0),
        Some(width),
        Some(js_round(size * 0.75)),
        Some(js_round(size * 0.2)),
        Some(js_round(size * 0.9)),
        Some(js_round(size * 0.22)),
        None,
        None,
        Some(size * 0.7),
        Some(0.0),
        Some(-js_round(size * 0.22)),
    ];
    let mut fields = [None; 12];
    for (index, field) in fields.iter_mut().enumerate() {
        *field = known
            .and_then(|values| values.get(index).copied().flatten())
            .or(estimate[index]);
    }
    let realm = host::realm_of_context(scope);
    host::wrap_new(
        scope,
        Backing::Data(Box::new(TextMetricsData(fields))),
        realm,
        "TextMetrics",
    )
}

h!(text_metric(scope, args, rv) {
  let id = host::this_obj(scope, args)?;
  let member = member_name(args);
  let index = RECORDED_ORDER.iter().position(|name| *name == member);
  let value = host::data_ref::<TextMetricsData, _>(id, |data| index.and_then(|index| data.0[index])).ok_or_else(|| Throw::Type("Illegal invocation".into()))?;
  match value {
    Some(number) => rv.set_double(number),
    None => rv.set_undefined(),
  }
  Ok(())
});

struct OutlineFace {
    units_per_em: f64,
    ascent: f64,
    descent: f64,
    advances: HashMap<String, f64>,
    kerning: HashMap<String, f64>,
}

pub struct EmojiStrike {
    pub size: f64,
    pub advance: f64,
    pub ascent: f64,
    pub descent: f64,
}

struct FontMetrics {
    regular: OutlineFace,
    italic: OutlineFace,
    emoji: EmojiStrike,
}

fn outline_face(value: Option<&serde_json::Value>) -> OutlineFace {
    let number = |name: &str| {
        value
            .and_then(|value| value.get(name))
            .and_then(|value| value.as_f64())
            .unwrap_or(0.0)
    };
    let table = |name: &str| -> HashMap<String, f64> {
        value
            .and_then(|value| value.get(name))
            .and_then(|value| value.as_object())
            .map(|map| {
                map.iter()
                    .map(|(key, value)| (key.clone(), value.as_f64().unwrap_or(0.0)))
                    .collect()
            })
            .unwrap_or_default()
    };
    OutlineFace {
        units_per_em: number("unitsPerEm"),
        ascent: number("ascent"),
        descent: number("descent"),
        advances: table("advances"),
        kerning: table("kerning"),
    }
}

fn font_metrics() -> &'static FontMetrics {
    crate::machine::memo(crate::machine::Slot::FontMetrics, || {
        let value: serde_json::Value =
            serde_json::from_value(crate::machine::file("font-metrics-linux.json"))
                .unwrap_or_default();
        let outline = value.get("outline");
        let emoji = value.get("emoji");
        let number = |name: &str, fallback: f64| {
            emoji
                .and_then(|emoji| emoji.get(name))
                .and_then(|value| value.as_f64())
                .unwrap_or(fallback)
        };
        FontMetrics {
            regular: outline_face(outline.and_then(|outline| outline.get("regular"))),
            italic: outline_face(outline.and_then(|outline| outline.get("italic"))),
            emoji: EmojiStrike {
                size: number("strikeSize", 109.0),
                advance: number("strikeAdvance", 136.0),
                ascent: strike_value("ascent", 101.0),
                descent: strike_value("descent", 27.0),
            },
        }
    })
}

fn strike_value(key: &str, fallback: f64) -> f64 {
    crate::machine::value("emojiStrike")
        .and_then(|strike| strike[key].as_f64())
        .unwrap_or(fallback)
}

pub fn emoji_strike() -> &'static EmojiStrike {
    &font_metrics().emoji
}

fn installed_fonts() -> &'static HashSet<String> {
    crate::machine::memo(crate::machine::Slot::Fonts, || {
        let value: serde_json::Value =
            serde_json::from_value(crate::machine::file("fonts-linux.json")).unwrap_or_default();
        value
            .get("local")
            .and_then(|value| value.as_array())
            .into_iter()
            .flatten()
            .filter_map(|family| family.as_str())
            .map(str::to_lowercase)
            .collect()
    })
}

const DESCRIPTOR_DEFAULTS: [(&str, &str); 13] = [
    ("style", "normal"),
    ("weight", "normal"),
    ("stretch", "normal"),
    ("unicodeRange", "U+0-10FFFF"),
    ("featureSettings", "normal"),
    ("variationSettings", "normal"),
    ("display", "auto"),
    ("ascentOverride", "normal"),
    ("descentOverride", "normal"),
    ("lineGapOverride", "normal"),
    ("sizeAdjust", "100%"),
    ("width", "normal"),
    ("variant", "normal"),
];

pub struct FaceData {
    descriptors: Vec<(&'static str, String)>,
    local: Option<String>,
    binary: bool,
    status: &'static str,
    loaded: Option<v8::Global<v8::Promise>>,
    resolver: Option<v8::Global<v8::PromiseResolver>>,
}

fn local_family(source: &str) -> Option<String> {
    let characters: Vec<char> = source.chars().collect();
    let pattern: Vec<char> = "local(".chars().collect();
    let mut start = 0;
    while start + pattern.len() <= characters.len() {
        if characters[start..start + pattern.len()] != pattern[..] {
            start += 1;
            continue;
        }
        let mut position = start + pattern.len();
        while position < characters.len() && characters[position].is_whitespace() {
            position += 1;
        }
        if matches!(characters.get(position), Some('"') | Some('\'')) {
            position += 1;
        }
        let begin = position;
        while position < characters.len() && !matches!(characters[position], '"' | '\'' | ')') {
            position += 1;
        }
        if position > begin {
            let mut end = position;
            if matches!(characters.get(end), Some('"') | Some('\'')) {
                end += 1;
            }
            while end < characters.len() && characters[end].is_whitespace() {
                end += 1;
            }
            if characters.get(end) == Some(&')') {
                return Some(characters[begin..position].iter().collect());
            }
        }
        start += 1;
    }
    None
}

h!(font_face_constructor(scope, args, rv) {
  if args.length() < 2 {
    return Err(Throw::Type(format!("Failed to construct 'FontFace': 2 arguments required, but only {} present.", args.length())));
  }
  let family = string_of(scope, args.get(0))?;
  let source = args.get(1);
  let binary = !source.is_string();
  let given = args.get(2);
  let mut descriptors = vec![("family", family)];
  for (name, initial) in DESCRIPTOR_DEFAULTS {
    let value = match dict_member(scope, given, name) {
      Some(value) => string_of(scope, value)?,
      None => initial.to_string(),
    };
    descriptors.push((name, value));
  }
  let local = if binary { None } else { local_family(&source.to_rust_string_lossy(scope)) };
  let state = FaceData { descriptors, local, binary, status: if binary { "loading" } else { "unloaded" }, loaded: None, resolver: None };
  host::adopt_this(scope, args.this(), Backing::Data(Box::new(state)));
  Ok(())
});

fn this_face<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    args: &v8::FunctionCallbackArguments<'s>,
) -> Result<ObjId, Throw> {
    let id = host::this_obj(scope, args)?;
    host::data_ref::<FaceData, _>(id, |_| ())
        .ok_or_else(|| Throw::Type("Illegal invocation".into()))?;
    Ok(id)
}

h!(face_descriptor(scope, args, rv) {
  let id = this_face(scope, args)?;
  let member = member_name(args);
  let value = host::data_ref::<FaceData, _>(id, |face| face.descriptors.iter().find(|(name, _)| *name == member).map(|(_, value)| value.clone())).flatten();
  match value {
    Some(text) => set_str(scope, rv, &text),
    None => {
      rv.set_undefined();
      Ok(())
    }
  }
});

h!(set_face_descriptor(scope, args, rv) {
  let id = this_face(scope, args)?;
  let member = member_name(args);
  let value = string_of(scope, args.get(0))?;
  host::data_mut::<FaceData, _>(id, |face| {
    if let Some(entry) = face.descriptors.iter_mut().find(|(name, _)| *name == member) {
      entry.1 = value;
    }
  });
  Ok(())
});

h!(face_status(scope, args, rv) {
  let id = this_face(scope, args)?;
  let status = host::data_ref::<FaceData, _>(id, |face| face.status).unwrap_or("error");
  set_str(scope, rv, status)
});

fn settle_face<'s, 'i>(
    scope: &mut v8::PinScope<'s, 'i>,
    args: v8::FunctionCallbackArguments<'s>,
    _rv: v8::ReturnValue<'s, v8::Value>,
) {
    let Ok(data) = v8::Local::<v8::Integer>::try_from(args.data()) else {
        return;
    };
    let face = data.value() as ObjId;
    let outcome = host::data_mut::<FaceData, _>(face, |state| {
        let available = state
            .local
            .as_ref()
            .map(|family| installed_fonts().contains(&family.to_lowercase()))
            .unwrap_or(false);
        state.status = if available { "loaded" } else { "error" };
        (available, state.binary, state.resolver.take())
    });
    let Some((available, binary, Some(resolver))) = outcome else {
        return;
    };
    let resolver = v8::Local::new(scope, &resolver);
    if available {
        let value = match host::wrapper(scope, face) {
            Some(object) => object.into(),
            None => v8::undefined(scope).into(),
        };
        resolver.resolve(scope, value);
    } else {
        let exception = if binary {
            crate::impls::dom_exception(scope, "SyntaxError", "Invalid font data in ArrayBuffer.")
        } else {
            crate::impls::dom_exception(scope, "NetworkError", "A network error occurred.")
        };
        resolver.reject(scope, exception);
    }
}

fn load_face<'s>(scope: &mut v8::PinScope<'s, '_>, face: ObjId) -> v8::Local<'s, v8::Value> {
    if let Some(existing) =
        host::data_ref::<FaceData, _>(face, |state| state.loaded.clone()).flatten()
    {
        return v8::Local::new(scope, &existing).into();
    }
    let resolver = v8::PromiseResolver::new(scope).expect("resolver");
    let promise = resolver.get_promise(scope);
    promise.mark_as_handled();
    let promise_global = v8::Global::new(scope, promise);
    let resolver_global = v8::Global::new(scope, resolver);
    host::data_mut::<FaceData, _>(face, |state| {
        state.status = "loading";
        state.loaded = Some(promise_global);
        state.resolver = Some(resolver_global);
    });
    let realm = with(|host| host.objects[face as usize].realm);
    let data = v8::Integer::new(scope, face as i32);
    if let Some(callback) = v8::Function::builder(settle_face)
        .data(data.into())
        .build(scope)
    {
        let callback: v8::Local<v8::Value> = callback.into();
        host::add_timer(
            Timer {
                realm,
                callback: v8::Global::new(scope, callback),
                args: Vec::new(),
                interval: None,
                nesting: 0,
            },
            0.0,
        );
    }
    promise.into()
}

h!(face_load(scope, args, rv) {
  let id = this_face(scope, args)?;
  let promise = load_face(scope, id);
  rv.set(promise);
  Ok(())
});

h!(face_loaded(scope, args, rv) {
  let id = this_face(scope, args)?;
  let (binary, existing) = host::data_ref::<FaceData, _>(id, |state| (state.binary, state.loaded.clone())).unwrap_or((false, None));
  if binary {
    let promise = load_face(scope, id);
    rv.set(promise);
    return Ok(());
  }
  match existing {
    Some(promise) => rv.set(v8::Local::new(scope, &promise).into()),
    None => {
      let resolver = v8::PromiseResolver::new(scope).ok_or(Throw::Pending)?;
      rv.set(resolver.get_promise(scope).into());
    }
  }
  Ok(())
});

thread_local! {
  static FONT_SETS: RefCell<HashMap<ObjId, Vec<ObjId>>> = RefCell::new(HashMap::new());
}

fn this_font_set<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    args: &v8::FunctionCallbackArguments<'s>,
) -> Result<ObjId, Throw> {
    let id = host::this_obj(scope, args)?;
    let realm = crate::impls::window::singleton_realm(id);
    let owned = with(|host| {
        host.realms
            .get(realm as usize)
            .and_then(|realm| realm.singletons.get("fonts").copied())
    }) == Some(id);
    if !owned {
        return Err(Throw::Type("Illegal invocation".into()));
    }
    Ok(id)
}

fn face_argument<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    value: v8::Local<'s, v8::Value>,
) -> Option<ObjId> {
    let object = as_object(scope, value)?;
    let id = host::obj_id(scope, object)?;
    host::data_ref::<FaceData, _>(id, |_| ())?;
    Some(id)
}

h!(font_set_ready(scope, args, rv) {
  let id = this_font_set(scope, args)?;
  let value = match host::wrapper(scope, id) {
    Some(object) => object.into(),
    None => v8::undefined(scope).into(),
  };
  rv.set(resolved(scope, value));
  Ok(())
});

h!(font_set_status(scope, args, rv) {
  this_font_set(scope, args)?;
  set_str(scope, rv, "loaded")
});

h!(font_set_size(scope, args, rv) {
  let id = this_font_set(scope, args)?;
  let size = FONT_SETS.with(|sets| sets.borrow().get(&id).map(Vec::len).unwrap_or(0));
  rv.set_uint32(size as u32);
  Ok(())
});

h!(font_set_add(scope, args, rv) {
  let id = this_font_set(scope, args)?;
  let face = face_argument(scope, args.get(0)).ok_or_else(|| Throw::Type("Illegal invocation".into()))?;
  FONT_SETS.with(|sets| {
    let mut sets = sets.borrow_mut();
    let members = sets.entry(id).or_default();
    if !members.contains(&face) {
      members.push(face);
    }
  });
  rv.set(args.this().into());
  Ok(())
});

h!(font_set_delete(scope, args, rv) {
  let id = this_font_set(scope, args)?;
  let face = face_argument(scope, args.get(0));
  let removed = FONT_SETS.with(|sets| {
    let mut sets = sets.borrow_mut();
    let members = sets.entry(id).or_default();
    match face.and_then(|face| members.iter().position(|member| *member == face)) {
      Some(index) => {
        members.remove(index);
        true
      }
      None => false,
    }
  });
  rv.set_bool(removed);
  Ok(())
});

h!(font_set_has(scope, args, rv) {
  let id = this_font_set(scope, args)?;
  let face = face_argument(scope, args.get(0));
  let found = FONT_SETS.with(|sets| face.map(|face| sets.borrow().get(&id).map(|members| members.contains(&face)).unwrap_or(false)).unwrap_or(false));
  rv.set_bool(found);
  Ok(())
});

h!(font_set_clear(scope, args, rv) {
  let id = this_font_set(scope, args)?;
  FONT_SETS.with(|sets| sets.borrow_mut().remove(&id));
  Ok(())
});

fn has_font_size(font: &str) -> bool {
    let characters: Vec<char> = font.chars().collect();
    (0..characters.len()).any(|index| {
        characters[index].is_ascii_digit()
            && ["px", "pt", "em", "rem", "%"].iter().any(|unit| {
                characters[index + 1..]
                    .iter()
                    .take(unit.chars().count())
                    .copied()
                    .eq(unit.chars())
            })
    })
}

fn families_of(font: &str) -> Vec<String> {
    let characters: Vec<char> = font.chars().collect();
    let mut list: Option<String> = None;
    'search: for index in 0..characters.len() {
        if !characters[index].is_ascii_digit() {
            continue;
        }
        for unit in ["px", "pt", "em", "rem", "%"] {
            let unit: Vec<char> = unit.chars().collect();
            let after = index + 1 + unit.len();
            if after > characters.len() || characters[index + 1..after] != unit[..] {
                continue;
            }
            let mut candidates = vec![after];
            if characters.get(after) == Some(&'/') {
                let mut end = after + 1;
                while end < characters.len() && !characters[end].is_whitespace() {
                    end += 1;
                }
                if end > after + 1 {
                    candidates.insert(0, end);
                }
            }
            for start in candidates {
                let mut position = start;
                while position < characters.len() && characters[position].is_whitespace() {
                    position += 1;
                }
                let rest: String = characters[position..].iter().collect();
                if position > start
                    && !rest.is_empty()
                    && !rest.contains(['\n', '\r', '\u{2028}', '\u{2029}'])
                {
                    list = Some(rest);
                    break 'search;
                }
            }
        }
    }
    let list = list.unwrap_or_else(|| font.to_string());
    list.split(',')
        .map(|family| {
            let trimmed = js_trim(family);
            let trimmed = trimmed.strip_prefix(['"', '\'']).unwrap_or(trimmed);
            trimmed
                .strip_suffix(['"', '\''])
                .unwrap_or(trimmed)
                .to_string()
        })
        .collect()
}

h!(font_set_check(scope, args, rv) {
  let font = string_of(scope, args.get(0))?;
  this_font_set(scope, args)?;
  if !has_font_size(&font) {
    return Err(Throw::Dom("SyntaxError", format!("Failed to execute 'check' on 'FontFaceSet': Could not resolve '{font}' as a font.")));
  }
  let generic = ["serif", "sans-serif", "monospace", "cursive", "fantasy", "system-ui"];
  let available = families_of(&font).iter().all(|family| {
    let lower = family.to_lowercase();
    installed_fonts().contains(&lower) || generic.contains(&lower.as_str())
  });
  rv.set_bool(available);
  Ok(())
});

h!(font_set_load(scope, args, rv) {
  this_font_set(scope, args)?;
  let empty = v8::Array::new(scope, 0).into();
  rv.set(resolved(scope, empty));
  Ok(())
});

const SVG_TEXT_CONTENT: [&str; 3] = ["text", "tspan", "textPath"];
const SVG_GRAPHICS: [&str; 18] = [
    "svg",
    "g",
    "defs",
    "use",
    "image",
    "switch",
    "path",
    "rect",
    "circle",
    "ellipse",
    "line",
    "polyline",
    "polygon",
    "text",
    "tspan",
    "textPath",
    "foreignObject",
    "a",
];

#[derive(Clone, Copy)]
struct Box2 {
    x: f64,
    y: f64,
    width: f64,
    height: f64,
}

const EMPTY_BOX: Box2 = Box2 {
    x: 0.0,
    y: 0.0,
    width: 0.0,
    height: 0.0,
};

struct TextLayout {
    scale: f64,
    own_scale: f64,
    x: f64,
    y: f64,
    scaled_width: f64,
    scaled_ascent: f64,
    scaled_descent: f64,
    clusters: Vec<(String, f64)>,
}

fn fround(value: f64) -> f64 {
    value as f32 as f64
}

fn snap_up(value: f64) -> f64 {
    (value * 64.0).ceil() / 64.0
}

fn svg_local(node: NodeId) -> Option<String> {
    dom(|dom| {
        dom.node(node)
            .element()
            .filter(|element| element.ns == Ns::Svg)
            .map(|element| element.local.clone())
    })
}

fn inline_style(node: NodeId, property: &str) -> String {
    dom(|dom| dom.attr(node, "style").map(str::to_string))
        .map(|style| {
            crate::impls::css::parse_declarations(&style)
                .items
                .into_iter()
                .rev()
                .find(|(name, _, _)| name == property)
                .map(|(_, value, _)| value)
                .unwrap_or_default()
        })
        .unwrap_or_default()
}

fn style_value(node: NodeId, property: &str) -> String {
    let mut current = Some(node);
    while let Some(id) = current {
        let value = inline_style(id, property);
        if !value.is_empty() {
            return value;
        }
        if property == "display" {
            return String::new();
        }
        current = dom(|dom| dom.parent_element(id));
    }
    String::new()
}

fn is_rendered(node: NodeId) -> bool {
    let (connected, doc) = dom(|dom| (dom.is_connected(node), dom.node(node).doc));
    if !connected {
        return false;
    }
    let Some(realm) = crate::impls::scripts::realm_of_node(node) else {
        return false;
    };
    let (has_view, frame) = with(|host| {
        host.realms
            .get(realm as usize)
            .map(|realm| (realm.doc == doc, realm.frame_element))
            .unwrap_or((false, None))
    });
    if !has_view {
        return false;
    }
    let mut inside_svg = false;
    let mut current = Some(node);
    while let Some(id) = current {
        if style_value(id, "display") == "none" {
            return false;
        }
        if svg_local(id).as_deref() == Some("svg") {
            inside_svg = true;
        }
        current = dom(|dom| dom.parent_element(id));
    }
    inside_svg
        && frame
            .map(|frame| dom(|dom| dom.is_connected(frame)))
            .unwrap_or(true)
}

fn declared_transform(node: NodeId) -> String {
    let Some(style) = dom(|dom| dom.attr(node, "style").map(str::to_string)) else {
        return String::new();
    };
    for part in style.split(';') {
        let trimmed = part.trim_start();
        if trimmed.len() < 9 || !trimmed[..9].eq_ignore_ascii_case("transform") {
            continue;
        }
        let rest = trimmed[9..].trim_start();
        let Some(value) = rest.strip_prefix(':') else {
            continue;
        };
        let value = value.trim();
        let lower = value.to_ascii_lowercase();
        let value = match lower.strip_suffix("!important") {
            Some(_) => value[..value.len() - 10].trim_end(),
            None => value,
        };
        return value.trim().to_string();
    }
    String::new()
}

fn token_number(text: &str) -> f64 {
    let trimmed = js_trim(text);
    if trimmed.is_empty() {
        return 0.0;
    }
    let unsigned = trimmed.strip_prefix(['+', '-']).unwrap_or(trimmed);
    if unsigned == "Infinity" {
        return if trimmed.starts_with('-') {
            f64::NEG_INFINITY
        } else {
            f64::INFINITY
        };
    }
    if !unsigned.chars().all(|character| {
        character.is_ascii_digit() || matches!(character, '.' | 'e' | 'E' | '+' | '-')
    }) {
        return f64::NAN;
    }
    trimmed.parse::<f64>().unwrap_or(f64::NAN)
}

fn scale_of<'s>(scope: &mut v8::PinScope<'s, '_>, transform: &str) -> (f64, f64) {
    let characters: Vec<char> = transform.chars().collect();
    let (mut x, mut y) = (1.0, 1.0);
    let mut position = 0;
    while position < characters.len() {
        if !characters[position].is_ascii_alphanumeric() {
            position += 1;
            continue;
        }
        let start = position;
        let mut end = position;
        while end < characters.len() && characters[end].is_ascii_alphanumeric() {
            end += 1;
        }
        let close = (characters.get(end) == Some(&'('))
            .then(|| {
                characters[end + 1..]
                    .iter()
                    .position(|character| *character == ')')
                    .map(|offset| end + 1 + offset)
            })
            .flatten();
        let Some(close) = close else {
            position = end;
            continue;
        };
        let name: String = characters[start..end]
            .iter()
            .collect::<String>()
            .to_lowercase();
        let inner: String = characters[end + 1..close].iter().collect();
        let values: Vec<f64> = inner
            .split(|character: char| character.is_whitespace() || character == ',')
            .filter(|part| !part.is_empty())
            .map(token_number)
            .collect();
        let first = values.first().copied().unwrap_or(1.0);
        match name.as_str() {
            "scale" => {
                x *= first;
                y *= values.get(1).copied().unwrap_or(first);
            }
            "scalex" => x *= first,
            "scaley" => y *= first,
            "matrix" if values.len() == 6 => {
                x *= pristine_number(scope, "hypot", &[first, values[1]]);
                y *= pristine_number(scope, "hypot", &[values[2], values[3]]);
            }
            _ => {}
        }
        position = close + 1;
    }
    (x, y)
}

fn pixel_size(text: &str) -> Option<f64> {
    let number = text.strip_suffix("px")?;
    if number.is_empty()
        || !number
            .chars()
            .all(|character| character.is_ascii_digit() || character == '.')
    {
        return None;
    }
    Some(if number == "." {
        f64::NAN
    } else {
        number.parse::<f64>().unwrap_or(f64::NAN)
    })
}

fn coordinate(node: NodeId, name: &str) -> f64 {
    let text = dom(|dom| dom.attr(node, name).map(str::to_string)).unwrap_or_else(|| "0".into());
    let first = js_trim(&text)
        .split(|character: char| character.is_whitespace() || character == ',')
        .next()
        .unwrap_or("0")
        .to_string();
    let value = parse_float(&first);
    if value.is_nan() || value == 0.0 {
        0.0
    } else {
        value
    }
}

fn parse_float(text: &str) -> f64 {
    let trimmed = js_trim(text);
    let characters: Vec<char> = trimmed.chars().collect();
    let mut end = 0;
    if matches!(characters.first(), Some('+') | Some('-')) {
        end = 1;
    }
    let rest: String = characters[end..].iter().collect();
    if rest.starts_with("Infinity") {
        return if characters.first() == Some(&'-') {
            f64::NEG_INFINITY
        } else {
            f64::INFINITY
        };
    }
    let mut digits = false;
    while end < characters.len() && characters[end].is_ascii_digit() {
        end += 1;
        digits = true;
    }
    if end < characters.len() && characters[end] == '.' {
        end += 1;
        while end < characters.len() && characters[end].is_ascii_digit() {
            end += 1;
            digits = true;
        }
    }
    if !digits {
        return f64::NAN;
    }
    if end < characters.len() && matches!(characters[end], 'e' | 'E') {
        let mut exponent_end = end + 1;
        if matches!(characters.get(exponent_end), Some('+') | Some('-')) {
            exponent_end += 1;
        }
        let exponent_start = exponent_end;
        while exponent_end < characters.len() && characters[exponent_end].is_ascii_digit() {
            exponent_end += 1;
        }
        if exponent_end > exponent_start {
            end = exponent_end;
        }
    }
    characters[..end]
        .iter()
        .collect::<String>()
        .parse::<f64>()
        .unwrap_or(f64::NAN)
}

fn layout_of<'s>(scope: &mut v8::PinScope<'s, '_>, node: NodeId) -> Option<TextLayout> {
    if !is_rendered(node) {
        return None;
    }
    let own = scale_of(scope, &declared_transform(node));
    let (mut scale_x, mut scale_y) = own;
    let mut current = dom(|dom| dom.parent_element(node));
    while let Some(id) = current {
        let ancestor = scale_of(scope, &declared_transform(id));
        scale_x *= ancestor.0;
        scale_y *= ancestor.1;
        current = dom(|dom| dom.parent_element(id));
    }
    let scale = fround(((scale_x * scale_x + scale_y * scale_y) / 2.0).sqrt());
    let font_size = pixel_size(&style_value(node, "font-size")).unwrap_or(16.0);
    let font_style = style_value(node, "font-style");
    let italic = font_style.contains("italic") || font_style.contains("oblique");
    let metrics = font_metrics();
    let face = if italic {
        &metrics.italic
    } else {
        &metrics.regular
    };
    let scaled_size = fround(font_size * scale);
    let outline_size = if scale == 1.0 {
        font_size
    } else {
        (scaled_size * 8.0).floor() / 8.0
    };
    let text = dom(|dom| dom.text_content(node)).unwrap_or_default();
    let parts = graphemes(scope, &text);
    let mut clusters = Vec::with_capacity(parts.len());
    let mut width = 0.0;
    for (index, part) in parts.iter().enumerate() {
        let advance = if has_emoji(scope, part) {
            (metrics.emoji.advance * scaled_size) / metrics.emoji.size
        } else {
            let kerning = parts
                .get(index + 1)
                .map(|next| {
                    face.kerning
                        .get(&format!("{part}{next}"))
                        .copied()
                        .unwrap_or(0.0)
                })
                .unwrap_or(0.0);
            let units = face
                .advances
                .get(part)
                .copied()
                .unwrap_or(face.units_per_em / 2.0)
                + kerning;
            (units * outline_size) / face.units_per_em
        };
        clusters.push((part.clone(), advance));
        width += advance;
    }
    Some(TextLayout {
        scale,
        own_scale: ((own.0 * own.0 + own.1 * own.1) / 2.0).sqrt(),
        x: coordinate(node, "x"),
        y: coordinate(node, "y"),
        scaled_width: snap_up(fround(width)),
        scaled_ascent: js_round((face.ascent * outline_size) / face.units_per_em),
        scaled_descent: js_round((face.descent * outline_size) / face.units_per_em),
        clusters,
    })
}

fn text_box(layout: &TextLayout) -> Box2 {
    Box2 {
        x: layout.x,
        y: fround(layout.y - fround(layout.scaled_ascent / layout.scale)),
        width: fround(layout.scaled_width / layout.scale),
        height: fround((layout.scaled_ascent + layout.scaled_descent) / layout.scale),
    }
}

fn text_box_in_parent(layout: &TextLayout) -> Box2 {
    if fround(layout.own_scale) == layout.scale {
        let x = fround(layout.x * layout.scale);
        return Box2 {
            x,
            y: fround(fround(layout.y * layout.scale) - layout.scaled_ascent),
            width: layout.scaled_width,
            height: layout.scaled_ascent + layout.scaled_descent,
        };
    }
    let inner = text_box(layout);
    Box2 {
        x: fround(inner.x * layout.own_scale),
        y: fround(inner.y * layout.own_scale),
        width: fround(inner.width * layout.own_scale),
        height: fround(inner.height * layout.own_scale),
    }
}

fn union(boxes: &[Box2]) -> Box2 {
    if boxes.is_empty() {
        return EMPTY_BOX;
    }
    let left = boxes
        .iter()
        .map(|item| item.x)
        .fold(f64::INFINITY, f64::min);
    let top = boxes
        .iter()
        .map(|item| item.y)
        .fold(f64::INFINITY, f64::min);
    let right = boxes
        .iter()
        .map(|item| item.x + item.width)
        .fold(f64::NEG_INFINITY, f64::max);
    let bottom = boxes
        .iter()
        .map(|item| item.y + item.height)
        .fold(f64::NEG_INFINITY, f64::max);
    Box2 {
        x: left,
        y: top,
        width: fround(right - left),
        height: fround(bottom - top),
    }
}

fn children_boxes<'s>(scope: &mut v8::PinScope<'s, '_>, node: NodeId) -> Vec<Box2> {
    let children = dom(|dom| dom.element_children(node));
    children
        .into_iter()
        .filter_map(|child| box_in_parent(scope, child))
        .collect()
}

fn box_in_parent<'s>(scope: &mut v8::PinScope<'s, '_>, node: NodeId) -> Option<Box2> {
    let local = svg_local(node)?;
    if local == "text" {
        let layout = layout_of(scope, node)?;
        return (!layout.clusters.is_empty()).then(|| text_box_in_parent(&layout));
    }
    if local != "g" && local != "svg" && local != "a" {
        return None;
    }
    let inner = union(&children_boxes(scope, node));
    let own = scale_of(scope, &declared_transform(node));
    Some(Box2 {
        x: fround(inner.x * own.0),
        y: fround(inner.y * own.1),
        width: fround(inner.width * own.0),
        height: fround(inner.height * own.1),
    })
}

fn svg_element<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    args: &v8::FunctionCallbackArguments<'s>,
    names: &[&str],
) -> Result<(NodeId, String), Throw> {
    let node = host::this_node(scope, args)?;
    let local = svg_local(node)
        .filter(|local| names.contains(&local.as_str()))
        .ok_or_else(|| Throw::Type("Illegal invocation".into()))?;
    Ok((node, local))
}

fn set_rect<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    rv: &mut v8::ReturnValue<'s, v8::Value>,
    rect: Box2,
) {
    let object = crate::impls::geometry::dom_rect(scope, rect.x, rect.y, rect.width, rect.height);
    rv.set(object.into());
}

fn svg_answer<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    args: &v8::FunctionCallbackArguments<'s>,
    node: NodeId,
    method: &str,
) -> Option<&'static serde_json::Value> {
    use sha2::{Digest, Sha256};
    let answers = crate::machine::value("svgAnswers")?.as_object()?;
    let root = dom(|dom| {
        if dom.is_connected(node) {
            dom.document_element(dom.node(node).doc)
        } else {
            None
        }
    })?;
    let markup = crate::impls::layout::layout_signature(&crate::html::outer_html(root));
    let digest: String = Sha256::digest(markup.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>()[..32]
        .to_string();
    let mut path: Vec<String> = Vec::new();
    let mut current = node;
    while let Some(parent) = dom(|dom| dom.parent_element(current)) {
        path.push(
            dom(|dom| {
                dom.element_children(parent)
                    .iter()
                    .position(|child| *child == current)
                    .unwrap_or(0)
            })
            .to_string(),
        );
        current = parent;
    }
    path.reverse();
    let values: Vec<v8::Local<v8::Value>> =
        (0..args.length()).map(|index| args.get(index)).collect();
    let list = v8::Array::new_with_elements(scope, &values);
    let parameters = v8::json::stringify(scope, list.into())
        .map(|text| text.to_rust_string_lossy(scope))
        .unwrap_or_else(|| "[]".into());
    answers.get(&format!(
        "{digest}|{}|{method}|{parameters}",
        path.join(".")
    ))
}

fn answer_svg<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    rv: &mut v8::ReturnValue<'s, v8::Value>,
    known: &serde_json::Value,
) {
    match known {
        serde_json::Value::Number(number) => rv.set_double(number.as_f64().unwrap_or(0.0)),
        other => {
            let field = |key: &str| other[key].as_f64().unwrap_or(0.0);
            set_rect(
                scope,
                rv,
                Box2 {
                    x: field("x"),
                    y: field("y"),
                    width: field("width"),
                    height: field("height"),
                },
            );
        }
    }
}

h!(get_bbox(scope, args, rv) {
  let (node, local) = svg_element(scope, args, &SVG_GRAPHICS)?;
  if let Some(known) = svg_answer(scope, args, node, "getBBox") {
    answer_svg(scope, rv, known);
    return Ok(());
  }
  let rect = if SVG_TEXT_CONTENT.contains(&local.as_str()) {
    layout_of(scope, node).filter(|layout| !layout.clusters.is_empty()).map(|layout| text_box(&layout)).unwrap_or(EMPTY_BOX)
  } else if !is_rendered(node) {
    EMPTY_BOX
  } else {
    union(&children_boxes(scope, node))
  };
  set_rect(scope, rv, rect);
  Ok(())
});

h!(get_computed_text_length(scope, args, rv) {
  let (node, _) = svg_element(scope, args, &SVG_TEXT_CONTENT)?;
  if let Some(known) = svg_answer(scope, args, node, "getComputedTextLength") {
    answer_svg(scope, rv, known);
    return Ok(());
  }
  let length = layout_of(scope, node).map(|layout| fround(layout.scaled_width / layout.scale)).unwrap_or(0.0);
  rv.set_double(length);
  Ok(())
});

h!(get_number_of_chars(scope, args, rv) {
  let (node, _) = svg_element(scope, args, &SVG_TEXT_CONTENT)?;
  let length = dom(|dom| dom.text_content(node)).unwrap_or_default().encode_utf16().count();
  rv.set_uint32(length as u32);
  Ok(())
});

h!(get_extent_of_char(scope, args, rv) {
  let (node, _) = svg_element(scope, args, &SVG_TEXT_CONTENT)?;
  if let Some(known) = svg_answer(scope, args, node, "getExtentOfChar") {
    answer_svg(scope, rv, known);
    return Ok(());
  }
  if args.length() == 0 {
    return Err(Throw::Type("Failed to execute 'getExtentOfChar' on 'SVGTextContentElement': 1 argument required, but only 0 present.".into()));
  }
  let index = to_uint32(number_of(scope, args.get(0))?) as usize;
  let layout = layout_of(scope, node);
  let length = dom(|dom| dom.text_content(node)).unwrap_or_default().encode_utf16().count();
  let out_of_range = |bound: usize| Throw::Dom("IndexSizeError", format!("Failed to execute 'getExtentOfChar' on 'SVGTextContentElement': The charnum provided ({index}) is greater than or equal to the maximum bound ({bound})."));
  let bound = if layout.is_some() { length } else { 0 };
  let Some(layout) = layout.filter(|_| index < length) else {
    return Err(out_of_range(bound));
  };
  let mut offset = 0.0;
  let mut position = 0;
  for (text, advance) in &layout.clusters {
    let units = text.encode_utf16().count();
    if index < position + units {
      let width = if layout.clusters.len() == 1 { layout.scaled_width } else { *advance };
      let rect = Box2 {
        x: fround(layout.x + fround(offset / layout.scale)),
        y: fround(layout.y - fround(layout.scaled_ascent / layout.scale)),
        width: fround(width / layout.scale),
        height: fround((layout.scaled_ascent + layout.scaled_descent) / layout.scale),
      };
      set_rect(scope, rv, rect);
      return Ok(());
    }
    position += units;
    offset += advance;
  }
  Err(out_of_range(length))
});

h!(get_sub_string_length(scope, args, rv) {
  let (node, _) = svg_element(scope, args, &SVG_TEXT_CONTENT)?;
  if let Some(known) = svg_answer(scope, args, node, "getSubStringLength") {
    answer_svg(scope, rv, known);
    return Ok(());
  }
  let Some(layout) = layout_of(scope, node) else {
    rv.set_double(0.0);
    return Ok(());
  };
  let start = to_uint32(number_of(scope, args.get(0))?) as f64;
  let end = start + to_uint32(number_of(scope, args.get(1))?) as f64;
  let mut position = 0.0;
  let mut width = 0.0;
  for (text, advance) in &layout.clusters {
    if position >= start && position < end {
      width += advance;
    }
    position += text.encode_utf16().count() as f64;
  }
  rv.set_double(fround(width / layout.scale));
  Ok(())
});

pub fn entries() -> Vec<Entry> {
    use Kind::*;
    let mut list: Vec<Entry> = Vec::new();
    for name in RECORDED_ORDER {
        list.push(("TextMetrics", name, Get, text_metric));
    }
    list.push(("FontFace", "family", Get, face_descriptor));
    list.push(("FontFace", "family", Set, set_face_descriptor));
    for (name, _) in DESCRIPTOR_DEFAULTS {
        list.push(("FontFace", name, Get, face_descriptor));
        list.push(("FontFace", name, Set, set_face_descriptor));
    }
    list.extend([
        (
            "FontFace",
            "constructor",
            Construct,
            font_face_constructor as crate::bindings::Handler,
        ),
        ("FontFace", "status", Get, face_status),
        ("FontFace", "loaded", Get, face_loaded),
        ("FontFace", "load", Method, face_load),
        ("FontFaceSet", "ready", Get, font_set_ready),
        ("FontFaceSet", "status", Get, font_set_status),
        ("FontFaceSet", "size", Get, font_set_size),
        ("FontFaceSet", "add", Method, font_set_add),
        ("FontFaceSet", "delete", Method, font_set_delete),
        ("FontFaceSet", "has", Method, font_set_has),
        ("FontFaceSet", "clear", Method, font_set_clear),
        ("FontFaceSet", "check", Method, font_set_check),
        ("FontFaceSet", "load", Method, font_set_load),
        ("SVGGraphicsElement", "getBBox", Method, get_bbox),
        (
            "SVGTextContentElement",
            "getComputedTextLength",
            Method,
            get_computed_text_length,
        ),
        (
            "SVGTextContentElement",
            "getNumberOfChars",
            Method,
            get_number_of_chars,
        ),
        (
            "SVGTextContentElement",
            "getExtentOfChar",
            Method,
            get_extent_of_char,
        ),
        (
            "SVGTextContentElement",
            "getSubStringLength",
            Method,
            get_sub_string_length,
        ),
    ]);
    list
}
