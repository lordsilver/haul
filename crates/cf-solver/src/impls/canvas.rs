use super::util::*;
use crate::bindings::{Kind, Throw, v8_str};
use crate::dom::{Ns, ObjId, RealmId};
use crate::h;
use crate::host::{self, Backing, Timer, dom};
use crate::impls::Entry;
use sha2::{Digest, Sha256};
use std::cell::RefCell;
use std::collections::HashMap;

const MAX_PIXELS: u64 = 1 << 24;

#[derive(Clone)]
pub struct Surface {
    pub width: u32,
    pub height: u32,
    pub pixels: Vec<u8>,
    pub log: Vec<String>,
    pub exact: bool,
}

impl Surface {
    pub fn new(width: f64, height: f64) -> Surface {
        let width = safe_dimension(width);
        let height = safe_dimension(height);
        let count = width as u64 * height as u64;
        let pixels = if count <= MAX_PIXELS {
            vec![0; (count * 4) as usize]
        } else {
            Vec::new()
        };
        Surface {
            width,
            height,
            pixels,
            log: vec![format!("size({width},{height})")],
            exact: true,
        }
    }

    pub fn signature(&self) -> String {
        let digest = Sha256::digest(self.log.join("\n").as_bytes());
        digest
            .iter()
            .take(16)
            .map(|byte| format!("{byte:02x}"))
            .collect()
    }
}

fn safe_dimension(value: f64) -> u32 {
    let floored = value.floor();
    if floored.is_nan() || floored <= 0.0 {
        0
    } else if floored >= u32::MAX as f64 {
        u32::MAX
    } else {
        floored as u32
    }
}

pub struct RecordedRead {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
    pub color_space: String,
    pub pixel_format: String,
    pub data: Option<Vec<u8>>,
    pub floats: Option<Vec<f32>>,
}

pub struct Recorded {
    pub reads: HashMap<String, Vec<RecordedRead>>,
    pub text: HashMap<String, Vec<Option<f64>>>,
    pub shaders: HashMap<String, Vec<u8>>,
}

pub fn recorded() -> &'static Recorded {
    crate::machine::memo(crate::machine::Slot::Canvas, || {
        let value: serde_json::Value =
            serde_json::from_value(crate::machine::file("canvas-chrome-158-linux.json"))
                .unwrap_or_default();
        let mut reads = HashMap::new();
        for (signature, items) in value
            .get("reads")
            .and_then(|value| value.as_object())
            .into_iter()
            .flatten()
        {
            let list = items
                .as_array()
                .into_iter()
                .flatten()
                .map(|item| RecordedRead {
                    x: item
                        .get("x")
                        .and_then(|value| value.as_f64())
                        .unwrap_or(0.0),
                    y: item
                        .get("y")
                        .and_then(|value| value.as_f64())
                        .unwrap_or(0.0),
                    width: item
                        .get("width")
                        .and_then(|value| value.as_f64())
                        .unwrap_or(0.0),
                    height: item
                        .get("height")
                        .and_then(|value| value.as_f64())
                        .unwrap_or(0.0),
                    color_space: item
                        .get("colorSpace")
                        .and_then(|value| value.as_str())
                        .unwrap_or("")
                        .to_string(),
                    pixel_format: item
                        .get("pixelFormat")
                        .and_then(|value| value.as_str())
                        .unwrap_or("")
                        .to_string(),
                    data: item
                        .get("data")
                        .and_then(|value| value.as_str())
                        .and_then(crate::impls::window::base64_decode),
                    floats: item
                        .get("floats")
                        .and_then(|value| value.as_array())
                        .map(|values| {
                            values
                                .iter()
                                .map(|value| value.as_f64().unwrap_or(0.0) as f32)
                                .collect()
                        }),
                })
                .collect();
            reads.insert(signature.clone(), list);
        }
        let mut text = HashMap::new();
        for (key, items) in value
            .get("text")
            .and_then(|value| value.as_object())
            .into_iter()
            .flatten()
        {
            text.insert(
                key.clone(),
                items
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(|item| item.as_f64())
                    .collect(),
            );
        }
        let mut shaders = HashMap::new();
        for (key, data) in value
            .get("shaders")
            .and_then(|value| value.as_object())
            .into_iter()
            .flatten()
        {
            if let Some(bytes) = data.as_str().and_then(crate::impls::window::base64_decode) {
                shaders.insert(key.clone(), bytes);
            }
        }
        Recorded {
            reads,
            text,
            shaders,
        }
    })
}

pub fn recorded_text(font: &str, text: &str) -> Option<&'static Vec<Option<f64>>> {
    recorded().text.get(&format!("{font}|{text}"))
}

pub fn recorded_shader_pixels(key: &str) -> Option<&'static Vec<u8>> {
    recorded().shaders.get(key)
}

thread_local! {
  static SURFACES: RefCell<HashMap<ObjId, Surface>> = RefCell::new(HashMap::new());
  static CONTEXTS: RefCell<HashMap<ObjId, (String, ObjId)>> = RefCell::new(HashMap::new());
  static NAMES: RefCell<HashMap<RealmId, u32>> = RefCell::new(HashMap::new());
  static PRISTINE: RefCell<Option<(v8::Global<v8::Context>, v8::Global<v8::Object>)>> = const { RefCell::new(None) };
}

const PRISTINE_SOURCE: &str = "(() => { const segmenter = new Intl.Segmenter(undefined, { granularity: 'grapheme' }); const pictographic = /\\p{Extended_Pictographic}|\\p{Regional_Indicator}/u; return { graphemes: (text) => Array.from(segmenter.segment(text), (part) => part.segment), emoji: (text) => pictographic.test(text), cos: Math.cos, sin: Math.sin, hypot: Math.hypot }; })()";

pub fn pristine<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    name: &str,
    arguments: &[v8::Local<'s, v8::Value>],
) -> Option<v8::Local<'s, v8::Value>> {
    let existing = PRISTINE.with(|pristine| {
        pristine.borrow().as_ref().map(|(context, helpers)| {
            (
                v8::Local::new(scope, context),
                v8::Local::new(scope, helpers),
            )
        })
    });
    let (context, helpers) = match existing {
        Some(found) => found,
        None => {
            let context = v8::Context::new(scope, Default::default());
            let helpers = {
                let scope = &mut v8::ContextScope::new(scope, context);
                let source = v8_str(scope, PRISTINE_SOURCE);
                let result = v8::Script::compile(scope, source, None)
                    .and_then(|script| script.run(scope))?;
                result.to_object(scope)?
            };
            let globals = (
                v8::Global::new(scope, context),
                v8::Global::new(scope, helpers),
            );
            PRISTINE.with(|pristine| *pristine.borrow_mut() = Some(globals));
            (context, helpers)
        }
    };
    let scope = &mut v8::ContextScope::new(scope, context);
    let function = get_prop(scope, helpers, name)?;
    let function = v8::Local::<v8::Function>::try_from(function).ok()?;
    let receiver = v8::undefined(scope).into();
    function.call(scope, receiver, arguments)
}

pub fn pristine_number<'s>(scope: &mut v8::PinScope<'s, '_>, name: &str, values: &[f64]) -> f64 {
    let arguments: Vec<v8::Local<v8::Value>> = values
        .iter()
        .map(|value| v8::Number::new(scope, *value).into())
        .collect();
    pristine(scope, name, &arguments)
        .and_then(|result| result.number_value(scope))
        .unwrap_or(f64::NAN)
}

pub fn graphemes<'s>(scope: &mut v8::PinScope<'s, '_>, text: &str) -> Vec<String> {
    let argument = v8_str(scope, text).into();
    let Some(result) = pristine(scope, "graphemes", &[argument]) else {
        return text.chars().map(String::from).collect();
    };
    let Ok(array) = v8::Local::<v8::Array>::try_from(result) else {
        return Vec::new();
    };
    (0..array.length())
        .filter_map(|index| array.get_index(scope, index))
        .map(|item| item.to_rust_string_lossy(scope))
        .collect()
}

pub fn has_emoji<'s>(scope: &mut v8::PinScope<'s, '_>, text: &str) -> bool {
    let argument = v8_str(scope, text).into();
    pristine(scope, "emoji", &[argument])
        .map(|result| result.is_true())
        .unwrap_or(false)
}

pub fn js_number(value: f64) -> String {
    if value.is_nan() {
        return "NaN".into();
    }
    if value == 0.0 {
        return "0".into();
    }
    if value.is_infinite() {
        return if value > 0.0 {
            "Infinity".into()
        } else {
            "-Infinity".into()
        };
    }
    let sign = if value < 0.0 { "-" } else { "" };
    let scientific = format!("{:e}", value.abs());
    let (mantissa, exponent) = scientific
        .split_once('e')
        .unwrap_or((scientific.as_str(), "0"));
    let digits: String = mantissa
        .chars()
        .filter(|character| *character != '.')
        .collect();
    let count = digits.len() as i32;
    let point = exponent.parse::<i32>().unwrap_or(0) + 1;
    let body = if count <= point && point <= 21 {
        format!("{digits}{}", "0".repeat((point - count) as usize))
    } else if 0 < point && point <= 21 {
        format!(
            "{}.{}",
            &digits[..point as usize],
            &digits[point as usize..]
        )
    } else if -6 < point && point <= 0 {
        format!("0.{}{digits}", "0".repeat((-point) as usize))
    } else {
        let shown = point - 1;
        let mantissa = if count == 1 {
            digits.clone()
        } else {
            format!("{}.{}", &digits[..1], &digits[1..])
        };
        format!(
            "{mantissa}e{}{}",
            if shown < 0 { "-" } else { "+" },
            shown.abs()
        )
    };
    format!("{sign}{body}")
}

pub fn js_round(value: f64) -> f64 {
    let floor = value.floor();
    if value - floor >= 0.5 {
        floor + 1.0
    } else {
        floor
    }
}

pub fn to_uint32(value: f64) -> u32 {
    if !value.is_finite() {
        return 0;
    }
    value.trunc().rem_euclid(4294967296.0) as u32
}

pub fn clamp_u8(value: f64) -> u8 {
    if value.is_nan() || value <= 0.0 {
        return 0;
    }
    if value >= 255.0 {
        return 255;
    }
    let floor = value.floor();
    let fraction = value - floor;
    let rounded = if fraction > 0.5 || (fraction == 0.5 && floor % 2.0 != 0.0) {
        floor + 1.0
    } else {
        floor
    };
    rounded as u8
}

pub fn is_js_whitespace(character: char) -> bool {
    character.is_whitespace() || character == '\u{feff}'
}

pub fn js_trim(text: &str) -> &str {
    text.trim_matches(is_js_whitespace)
}

pub fn string_of<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    value: v8::Local<'s, v8::Value>,
) -> Result<String, Throw> {
    if value.is_number() {
        return Ok(js_number(value.number_value(scope).unwrap_or(f64::NAN)));
    }
    if value.is_symbol() {
        let symbol = v8::Local::<v8::Symbol>::try_from(value).map_err(|_| Throw::Pending)?;
        let description = symbol.description(scope);
        let text = if description.is_undefined() {
            String::new()
        } else {
            description.to_rust_string_lossy(scope)
        };
        return Ok(format!("Symbol({text})"));
    }
    host::to_string(scope, value)
}

pub fn number_of<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    value: v8::Local<'s, v8::Value>,
) -> Result<f64, Throw> {
    value.number_value(scope).ok_or(Throw::Pending)
}

fn is_plain_object(value: v8::Local<v8::Value>) -> bool {
    value.is_object() && !value.is_function()
}

pub fn as_object<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    value: v8::Local<'s, v8::Value>,
) -> Option<v8::Local<'s, v8::Object>> {
    if !value.is_object() {
        return None;
    }
    value.to_object(scope)
}

pub fn dict_member<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    dict: v8::Local<'s, v8::Value>,
    name: &str,
) -> Option<v8::Local<'s, v8::Value>> {
    let object = as_object(scope, dict)?;
    get_prop(scope, object, name).filter(|value| !value.is_undefined())
}

pub fn object_id<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    value: v8::Local<'s, v8::Value>,
) -> Option<ObjId> {
    let object = as_object(scope, value)?;
    host::obj_id(scope, object)
}

fn join_args<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    args: &v8::FunctionCallbackArguments<'s>,
    start: i32,
) -> Result<String, Throw> {
    let mut parts = Vec::new();
    for index in start..args.length() {
        let value = args.get(index);
        parts.push(if value.is_null_or_undefined() {
            String::new()
        } else {
            string_of(scope, value)?
        });
    }
    Ok(parts.join(","))
}

fn numbers_of<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    args: &v8::FunctionCallbackArguments<'s>,
    start: i32,
) -> Result<Vec<f64>, Throw> {
    let mut numbers = Vec::new();
    for index in start..args.length() {
        numbers.push(number_of(scope, args.get(index))?);
    }
    Ok(numbers)
}

fn paint_name(id: ObjId) -> Option<String> {
    host::data_ref::<Gradient, _>(id, |gradient| gradient.name.clone())
        .or_else(|| host::data_ref::<Pattern, _>(id, |pattern| pattern.name.clone()))
}

fn describe<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    value: v8::Local<'s, v8::Value>,
) -> Result<String, Throw> {
    if !is_plain_object(value) {
        return string_of(scope, value);
    }
    if let Some(id) = object_id(scope, value) {
        if let Some(name) = paint_name(id) {
            return Ok(name);
        }
        if let Some(signature) =
            SURFACES.with(|surfaces| surfaces.borrow().get(&id).map(Surface::signature))
        {
            return Ok(format!("surface:{signature}"));
        }
    }
    if let Ok(array) = v8::Local::<v8::Array>::try_from(value) {
        let mut parts = Vec::new();
        for index in 0..array.length() {
            let item = array.get_index(scope, index).ok_or(Throw::Pending)?;
            parts.push(describe(scope, item)?);
        }
        return Ok(format!("[{}]", parts.join(",")));
    }
    let text = v8::json::stringify(scope, value)
        .ok_or(Throw::Pending)?
        .to_rust_string_lossy(scope);
    Ok(if text == "undefined" {
        "object".into()
    } else {
        text
    })
}

fn describe_args<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    args: &v8::FunctionCallbackArguments<'s>,
) -> Result<String, Throw> {
    let mut parts = Vec::new();
    for index in 0..args.length() {
        parts.push(describe(scope, args.get(index))?);
    }
    Ok(parts.join(","))
}

type Color = [f64; 4];

fn named_color(name: &str) -> Option<&'static str> {
    Some(match name {
        "black" => "#000000",
        "white" => "#ffffff",
        "red" => "#ff0000",
        "green" => "#008000",
        "lime" => "#00ff00",
        "blue" => "#0000ff",
        "yellow" => "#ffff00",
        "orange" => "#ffa500",
        "purple" => "#800080",
        "gray" | "grey" => "#808080",
        "silver" => "#c0c0c0",
        "maroon" => "#800000",
        "navy" => "#000080",
        "teal" => "#008080",
        "olive" => "#808000",
        "aqua" | "cyan" => "#00ffff",
        "fuchsia" | "magenta" => "#ff00ff",
        "pink" => "#ffc0cb",
        "brown" => "#a52a2a",
        _ => return None,
    })
}

fn js_min(left: f64, right: f64) -> f64 {
    if left.is_nan() || right.is_nan() {
        f64::NAN
    } else {
        left.min(right)
    }
}

fn js_max(left: f64, right: f64) -> f64 {
    if left.is_nan() || right.is_nan() {
        f64::NAN
    } else {
        left.max(right)
    }
}

fn decimal_number(text: &str) -> f64 {
    if text.is_empty() || text == "." {
        f64::NAN
    } else {
        text.parse::<f64>().unwrap_or(f64::NAN)
    }
}

fn take_decimal(characters: &[char], position: &mut usize) -> Option<String> {
    let start = *position;
    while *position < characters.len()
        && (characters[*position].is_ascii_digit() || characters[*position] == '.')
    {
        *position += 1;
    }
    (*position > start).then(|| characters[start..*position].iter().collect())
}

fn skip_whitespace(characters: &[char], position: &mut usize) -> bool {
    let mut space = false;
    while *position < characters.len() && is_js_whitespace(characters[*position]) {
        space |= characters[*position] == ' ';
        *position += 1;
    }
    space
}

fn take_separator(characters: &[char], position: &mut usize) -> bool {
    let space = skip_whitespace(characters, position);
    if characters.get(*position) == Some(&',') {
        *position += 1;
        skip_whitespace(characters, position);
        return true;
    }
    space
}

fn parse_functional(text: &str) -> Option<Color> {
    let rest = text
        .strip_prefix("rgba(")
        .or_else(|| text.strip_prefix("rgb("))?;
    let characters: Vec<char> = rest.chars().collect();
    let mut position = 0;
    skip_whitespace(&characters, &mut position);
    let red = take_decimal(&characters, &mut position)?;
    if !take_separator(&characters, &mut position) {
        return None;
    }
    let green = take_decimal(&characters, &mut position)?;
    if !take_separator(&characters, &mut position) {
        return None;
    }
    let blue = take_decimal(&characters, &mut position)?;
    skip_whitespace(&characters, &mut position);
    let mut alpha = 1.0;
    if matches!(characters.get(position), Some(',') | Some('/')) {
        position += 1;
        skip_whitespace(&characters, &mut position);
        let number = take_decimal(&characters, &mut position)?;
        let percent = characters.get(position) == Some(&'%');
        if percent {
            position += 1;
        }
        skip_whitespace(&characters, &mut position);
        alpha = if percent {
            decimal_number(&number) / 100.0
        } else {
            decimal_number(&number)
        };
    }
    if characters.get(position) != Some(&')') || position + 1 != characters.len() {
        return None;
    }
    Some([
        js_round(decimal_number(&red)),
        js_round(decimal_number(&green)),
        js_round(decimal_number(&blue)),
        js_min(1.0, js_max(0.0, alpha)),
    ])
}

fn parse_color(input: &str) -> Option<Color> {
    let text = js_trim(input).to_lowercase();
    if text == "transparent" {
        return Some([0.0, 0.0, 0.0, 0.0]);
    }
    let candidate = named_color(&text).unwrap_or(&text);
    if let Some(hex) = candidate.strip_prefix('#')
        && [3, 4, 6, 8].contains(&hex.len())
        && hex
            .chars()
            .all(|character| character.is_ascii_digit() || ('a'..='f').contains(&character))
    {
        let digits: String = if hex.len() <= 4 {
            hex.chars().flat_map(|digit| [digit, digit]).collect()
        } else {
            hex.to_string()
        };
        let channel = |index: usize| {
            u8::from_str_radix(&digits[index * 2..index * 2 + 2], 16).unwrap_or(0) as f64
        };
        return Some([
            channel(0),
            channel(1),
            channel(2),
            if digits.len() == 8 {
                channel(3) / 255.0
            } else {
                1.0
            },
        ]);
    }
    parse_functional(&text)
}

fn round_alpha(alpha: f64) -> f64 {
    if !alpha.is_finite() {
        return alpha;
    }
    let exact = format!("{:.1100}", alpha.abs());
    let Some((whole, fraction)) = exact.split_once('.') else {
        return alpha;
    };
    let mut scaled: f64 = format!("{whole}{}", &fraction[..3]).parse().unwrap_or(0.0);
    if fraction.as_bytes()[3] >= b'5' {
        scaled += 1.0;
    }
    let rounded = scaled / 1000.0;
    if alpha < 0.0 { -rounded } else { rounded }
}

fn hex_channel(value: f64) -> String {
    let text = if value.is_finite() && value.fract() == 0.0 && value >= 0.0 {
        format!("{:x}", value as u64)
    } else {
        js_number(value)
    };
    if text.len() < 2 {
        format!("0{text}")
    } else {
        text
    }
}

fn serialize_color(color: Color) -> String {
    if color[3] >= 1.0 {
        return format!(
            "#{}{}{}",
            hex_channel(color[0]),
            hex_channel(color[1]),
            hex_channel(color[2])
        );
    }
    format!(
        "rgba({}, {}, {}, {})",
        js_number(color[0]),
        js_number(color[1]),
        js_number(color[2]),
        js_number(round_alpha(color[3]))
    )
}

fn looks_like_color(input: &str) -> bool {
    let text = js_trim(input).to_lowercase();
    if text == "currentcolor" {
        return true;
    }
    let Some(open) = text.find('(') else {
        return false;
    };
    let name = &text[..open];
    let inner = &text[open + 1..];
    [
        "color",
        "color-mix",
        "hsl",
        "hsla",
        "hwb",
        "lab",
        "lch",
        "oklab",
        "oklch",
    ]
    .contains(&name)
        && inner.len() > 1
        && inner.ends_with(')')
        && !inner[..inner.len() - 1]
            .chars()
            .any(|character| matches!(character, '\n' | '\r' | '\u{2028}' | '\u{2029}'))
}

fn font_shorthand_valid(font: &str) -> bool {
    let characters: Vec<char> = font.chars().collect();
    const UNITS: [&str; 13] = [
        "px", "pt", "pc", "em", "rem", "ex", "ch", "vh", "vw", "in", "cm", "mm", "%",
    ];
    for index in 0..characters.len() {
        if !characters[index].is_ascii_digit() {
            continue;
        }
        for unit in UNITS {
            let unit: Vec<char> = unit.chars().collect();
            let end = index + 1 + unit.len();
            if end > characters.len() || characters[index + 1..end] != unit[..] {
                continue;
            }
            let mut position = end;
            while position < characters.len() && is_js_whitespace(characters[position]) {
                position += 1;
            }
            if position > end && position < characters.len() {
                return true;
            }
        }
    }
    false
}

pub fn font_pixel_size(font: &str) -> f64 {
    let characters: Vec<char> = font.chars().collect();
    let mut index = 0;
    while index < characters.len() {
        if characters[index].is_ascii_digit() || characters[index] == '.' {
            let start = index;
            while index < characters.len()
                && (characters[index].is_ascii_digit() || characters[index] == '.')
            {
                index += 1;
            }
            if characters.get(index) == Some(&'p') && characters.get(index + 1) == Some(&'x') {
                return decimal_number(&characters[start..index].iter().collect::<String>());
            }
        } else {
            index += 1;
        }
    }
    10.0
}

#[derive(Clone, Copy)]
enum Initial {
    Number(f64),
    Text(&'static str),
    Flag(bool),
}

const PROPERTIES: &[(&str, Initial)] = &[
    ("globalAlpha", Initial::Number(1.0)),
    ("globalCompositeOperation", Initial::Text("source-over")),
    ("filter", Initial::Text("none")),
    ("imageSmoothingEnabled", Initial::Flag(true)),
    ("imageSmoothingQuality", Initial::Text("low")),
    ("strokeStyle", Initial::Text("#000000")),
    ("fillStyle", Initial::Text("#000000")),
    ("shadowOffsetX", Initial::Number(0.0)),
    ("shadowOffsetY", Initial::Number(0.0)),
    ("shadowBlur", Initial::Number(0.0)),
    ("shadowColor", Initial::Text("rgba(0, 0, 0, 0)")),
    ("lineWidth", Initial::Number(1.0)),
    ("lineCap", Initial::Text("butt")),
    ("lineJoin", Initial::Text("miter")),
    ("miterLimit", Initial::Number(10.0)),
    ("lineDashOffset", Initial::Number(0.0)),
    ("font", Initial::Text("10px sans-serif")),
    ("textAlign", Initial::Text("start")),
    ("textBaseline", Initial::Text("alphabetic")),
    ("direction", Initial::Text("ltr")),
    ("fontKerning", Initial::Text("auto")),
    ("fontStretch", Initial::Text("normal")),
    ("fontVariantCaps", Initial::Text("normal")),
    ("letterSpacing", Initial::Text("0px")),
    ("textRendering", Initial::Text("auto")),
    ("wordSpacing", Initial::Text("0px")),
    ("lang", Initial::Text("inherit")),
];

fn allowed_values(property: &str) -> Option<&'static [&'static str]> {
    Some(match property {
        "imageSmoothingQuality" => &["low", "medium", "high"],
        "lineCap" => &["butt", "round", "square"],
        "lineJoin" => &["round", "bevel", "miter"],
        "textAlign" => &["start", "end", "left", "right", "center"],
        "textBaseline" => &[
            "top",
            "hanging",
            "middle",
            "alphabetic",
            "ideographic",
            "bottom",
        ],
        "direction" => &["ltr", "rtl", "inherit"],
        "fontKerning" => &["auto", "normal", "none"],
        "fontStretch" => &[
            "ultra-condensed",
            "extra-condensed",
            "condensed",
            "semi-condensed",
            "normal",
            "semi-expanded",
            "expanded",
            "extra-expanded",
            "ultra-expanded",
        ],
        "fontVariantCaps" => &[
            "normal",
            "small-caps",
            "all-small-caps",
            "petite-caps",
            "all-petite-caps",
            "unicase",
            "titling-caps",
        ],
        "textRendering" => &[
            "auto",
            "optimizeSpeed",
            "optimizeLegibility",
            "geometricPrecision",
        ],
        "globalCompositeOperation" => &[
            "source-over",
            "source-in",
            "source-out",
            "source-atop",
            "destination-over",
            "destination-in",
            "destination-out",
            "destination-atop",
            "lighter",
            "copy",
            "xor",
            "multiply",
            "screen",
            "overlay",
            "darken",
            "lighten",
            "color-dodge",
            "color-burn",
            "hard-light",
            "soft-light",
            "difference",
            "exclusion",
            "hue",
            "saturation",
            "color",
            "luminosity",
            "plus-lighter",
        ],
        _ => return None,
    })
}

const LOGGED_METHODS: &[&str] = &[
    "beginPath",
    "closePath",
    "moveTo",
    "lineTo",
    "quadraticCurveTo",
    "bezierCurveTo",
    "arcTo",
    "rect",
    "roundRect",
    "arc",
    "ellipse",
    "fill",
    "stroke",
    "clip",
    "strokeRect",
    "fillText",
    "strokeText",
    "setLineDash",
    "beginLayer",
    "endLayer",
    "drawFocusIfNeeded",
];

#[derive(Clone)]
enum StateValue {
    Number(f64),
    Text(String),
    Flag(bool),
    Paint(ObjId, String),
}

impl StateValue {
    fn initial(initial: Initial) -> StateValue {
        match initial {
            Initial::Number(value) => StateValue::Number(value),
            Initial::Text(value) => StateValue::Text(value.to_string()),
            Initial::Flag(value) => StateValue::Flag(value),
        }
    }

    fn describe(&self) -> String {
        match self {
            StateValue::Number(value) => js_number(*value),
            StateValue::Text(value) => value.clone(),
            StateValue::Flag(value) => value.to_string(),
            StateValue::Paint(_, name) => name.clone(),
        }
    }
}

#[derive(Clone, Copy)]
struct Settings {
    alpha: bool,
    color_space: &'static str,
    color_type: &'static str,
    will_read_frequently: bool,
}

struct Saved {
    values: Vec<StateValue>,
    matrix: [f64; 6],
    clipped: bool,
    line_dash: Vec<f64>,
}

struct EmojiDraw {
    text: String,
    x: f64,
    y: f64,
    font_size: f64,
}

pub struct Context2d {
    canvas: ObjId,
    settings: Settings,
    values: Vec<StateValue>,
    matrix: [f64; 6],
    clipped: bool,
    line_dash: Vec<f64>,
    stack: Vec<Saved>,
    emoji: Vec<EmojiDraw>,
}

const IDENTITY: [f64; 6] = [1.0, 0.0, 0.0, 1.0, 0.0, 0.0];

impl Context2d {
    fn defaults() -> Vec<StateValue> {
        PROPERTIES
            .iter()
            .map(|(_, initial)| StateValue::initial(*initial))
            .collect()
    }

    fn value(&self, property: &str) -> &StateValue {
        let index = PROPERTIES
            .iter()
            .position(|(name, _)| *name == property)
            .unwrap_or(0);
        &self.values[index]
    }

    fn number(&self, property: &str) -> f64 {
        match self.value(property) {
            StateValue::Number(value) => *value,
            _ => f64::NAN,
        }
    }

    fn text(&self, property: &str) -> String {
        match self.value(property) {
            StateValue::Text(value) => value.clone(),
            other => other.describe(),
        }
    }

    fn plain(&self) -> bool {
        let [a, b, c, d, e, f] = self.matrix;
        let shadow_alpha = match self.value("shadowColor") {
            StateValue::Text(text) => parse_color(text).map(|color| color[3]).unwrap_or(1.0),
            _ => 1.0,
        };
        let shadow_drawn = shadow_alpha > 0.0
            && (self.number("shadowBlur") != 0.0
                || self.number("shadowOffsetX") != 0.0
                || self.number("shadowOffsetY") != 0.0);
        a == 1.0
            && b == 0.0
            && c == 0.0
            && d == 1.0
            && is_integer(e)
            && is_integer(f)
            && !self.clipped
            && self.number("globalAlpha") == 1.0
            && self.text("filter") == "none"
            && !shadow_drawn
            && self.settings.color_space == "srgb"
            && self.settings.color_type == "unorm8"
    }
}

fn is_integer(value: f64) -> bool {
    value.is_finite() && value.fract() == 0.0
}

pub struct OffscreenData {
    pub width: u32,
    pub height: u32,
}

pub struct BitmapData;

pub struct Gradient {
    name: String,
    context: ObjId,
}

pub struct Pattern {
    name: String,
}

pub struct ImageDataFields {
    pub width: f64,
    pub height: f64,
    pub data: v8::Global<v8::Value>,
    pub color_space: String,
    pub pixel_format: String,
}

pub struct Path2dData;

fn canvas_dimension(value: Option<&str>, fallback: u32) -> u32 {
    let Some(text) = value else { return fallback };
    let trimmed = text.trim_start_matches([' ', '\t', '\n', '\x0c', '\r']);
    let digits = trimmed.strip_prefix('+').unwrap_or(trimmed);
    let end = digits
        .find(|character: char| !character.is_ascii_digit())
        .unwrap_or(digits.len());
    if end == 0 {
        return fallback;
    }
    match digits[..end].parse::<u64>() {
        Ok(value) if value <= 2147483647 => value as u32,
        _ => fallback,
    }
}

fn is_canvas_element(owner: ObjId) -> Option<crate::dom::NodeId> {
    let node = host::node_of_obj(owner)?;
    dom(|dom| {
        dom.node(node)
            .element()
            .map(|element| element.ns == Ns::Html && element.local == "canvas")
            .unwrap_or(false)
    })
    .then_some(node)
}

fn owner_size(owner: ObjId) -> (u32, u32) {
    if let Some(node) = host::node_of_obj(owner) {
        return dom(|dom| {
            (
                canvas_dimension(dom.attr(node, "width"), 300),
                canvas_dimension(dom.attr(node, "height"), 150),
            )
        });
    }
    host::data_ref::<OffscreenData, _>(owner, |data| (data.width, data.height)).unwrap_or((0, 0))
}

fn is_sized_owner(owner: ObjId) -> bool {
    is_canvas_element(owner).is_some()
        || host::data_ref::<OffscreenData, _>(owner, |_| ()).is_some()
}

fn ensure_surface(owner: ObjId) {
    let (width, height) = owner_size(owner);
    SURFACES.with(|surfaces| {
        let mut surfaces = surfaces.borrow_mut();
        let fits = surfaces
            .get(&owner)
            .map(|surface| surface.width == width && surface.height == height)
            .unwrap_or(false);
        if !fits {
            surfaces.insert(owner, Surface::new(width as f64, height as f64));
        }
    });
}

fn with_surface<R>(owner: ObjId, f: impl FnOnce(&mut Surface) -> R) -> R {
    ensure_surface(owner);
    SURFACES.with(|surfaces| f(surfaces.borrow_mut().get_mut(&owner).expect("surface")))
}

fn attached<R>(owner: ObjId, f: impl FnOnce(&mut Surface) -> R) -> Option<R> {
    SURFACES.with(|surfaces| surfaces.borrow_mut().get_mut(&owner).map(f))
}

pub fn current_size(owner: ObjId) -> (u32, u32) {
    with_surface(owner, |surface| (surface.width, surface.height))
}

pub fn owner_value<'s>(scope: &mut v8::PinScope<'s, '_>, owner: ObjId) -> v8::Local<'s, v8::Value> {
    if let Some(node) = host::node_of_obj(owner) {
        return host::wrap_node(scope, node).into();
    }
    host::create_wrapper(scope, owner, "OffscreenCanvas").into()
}

fn resolve(surface: &mut Surface) -> bool {
    if surface.exact {
        return true;
    }
    let signature = surface.signature();
    let full = recorded().reads.get(&signature).and_then(|reads| {
        reads.iter().find(|read| {
            read.data.is_some()
                && read.x == 0.0
                && read.y == 0.0
                && read.width == surface.width as f64
                && read.height == surface.height as f64
                && read.pixel_format == "rgba-unorm8"
                && read.color_space == "srgb"
        })
    });
    match full.and_then(|read| read.data.clone()) {
        Some(data) => {
            surface.pixels = data;
            surface.exact = true;
            true
        }
        None => false,
    }
}

fn crop(
    pixels: &[u8],
    source_width: i64,
    source_height: i64,
    x: i64,
    y: i64,
    width: i64,
    height: i64,
) -> Vec<u8> {
    let mut out = vec![0u8; (width.max(0) * height.max(0) * 4) as usize];
    for row in 0..height {
        let source_row = y + row;
        if source_row < 0 || source_row >= source_height {
            continue;
        }
        for column in 0..width {
            let source_column = x + column;
            if source_column < 0 || source_column >= source_width {
                continue;
            }
            let from = ((source_row * source_width + source_column) * 4) as usize;
            let to = ((row * width + column) * 4) as usize;
            let end = (from + 4).min(pixels.len());
            if from < end {
                out[to..to + (end - from)].copy_from_slice(&pixels[from..end]);
            }
        }
    }
    out
}

enum ReadResult {
    Bytes(Vec<u8>),
    Floats(Vec<f32>),
}

fn read_surface(
    surface: &mut Surface,
    x: i64,
    y: i64,
    width: i64,
    height: i64,
    color_space: &str,
    pixel_format: &str,
) -> ReadResult {
    let plain = color_space == "srgb" && pixel_format == "rgba-unorm8";
    if plain && (surface.exact || resolve(surface)) {
        return ReadResult::Bytes(crop(
            &surface.pixels,
            surface.width as i64,
            surface.height as i64,
            x,
            y,
            width,
            height,
        ));
    }
    let signature = surface.signature();
    let found = recorded().reads.get(&signature).and_then(|reads| {
        reads.iter().find(|read| {
            read.color_space == color_space
                && read.pixel_format == pixel_format
                && read.x <= x as f64
                && read.y <= y as f64
                && read.x + read.width >= (x + width) as f64
                && read.y + read.height >= (y + height) as f64
        })
    });
    if let Some(read) = found {
        if let Some(floats) = &read.floats {
            return ReadResult::Floats(floats.clone());
        }
        if let Some(data) = &read.data {
            return ReadResult::Bytes(crop(
                data,
                read.width as i64,
                read.height as i64,
                x - read.x as i64,
                y - read.y as i64,
                width,
                height,
            ));
        }
    }
    if pixel_format == "rgba-float16" {
        return ReadResult::Floats(vec![0.0; (width * height * 4) as usize]);
    }
    ReadResult::Bytes(crop(
        &surface.pixels,
        surface.width as i64,
        surface.height as i64,
        x,
        y,
        width,
        height,
    ))
}

fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = 0xffff_ffffu32;
    for byte in bytes {
        crc ^= *byte as u32;
        for _ in 0..8 {
            crc = if crc & 1 != 0 {
                (crc >> 1) ^ 0xedb8_8320
            } else {
                crc >> 1
            };
        }
    }
    !crc
}

fn adler32(bytes: &[u8]) -> u32 {
    let (mut low, mut high) = (1u32, 0u32);
    for chunk in bytes.chunks(5552) {
        for byte in chunk {
            low += *byte as u32;
            high += low;
        }
        low %= 65521;
        high %= 65521;
    }
    (high << 16) | low
}

fn zlib_stored(data: &[u8]) -> Vec<u8> {
    let mut out = vec![0x78, 0x01];
    let blocks: Vec<&[u8]> = if data.is_empty() {
        vec![&[][..]]
    } else {
        data.chunks(65535).collect()
    };
    let count = blocks.len();
    for (index, block) in blocks.into_iter().enumerate() {
        out.push(if index + 1 == count { 1 } else { 0 });
        let length = block.len() as u16;
        out.extend_from_slice(&length.to_le_bytes());
        out.extend_from_slice(&(!length).to_le_bytes());
        out.extend_from_slice(block);
    }
    out.extend_from_slice(&adler32(data).to_be_bytes());
    out
}

fn png_chunk(out: &mut Vec<u8>, kind: &[u8; 4], body: &[u8]) {
    out.extend_from_slice(&(body.len() as u32).to_be_bytes());
    let mut tagged = kind.to_vec();
    tagged.extend_from_slice(body);
    out.extend_from_slice(&tagged);
    out.extend_from_slice(&crc32(&tagged).to_be_bytes());
}

fn encode_png(surface: &mut Surface) -> Vec<u8> {
    resolve(surface);
    let mut header = Vec::with_capacity(13);
    header.extend_from_slice(&surface.width.to_be_bytes());
    header.extend_from_slice(&surface.height.to_be_bytes());
    header.extend_from_slice(&[8, 6, 0, 0, 0]);
    let stride = surface.width as usize * 4;
    let count = surface.width as u64 * surface.height as u64;
    let mut rows = Vec::new();
    if count <= MAX_PIXELS {
        rows.reserve((stride + 1) * surface.height as usize);
        for row in 0..surface.height as usize {
            rows.push(0);
            let start = row * stride;
            for index in start..start + stride {
                rows.push(surface.pixels.get(index).copied().unwrap_or(0));
            }
        }
    }
    let mut out = vec![137, 80, 78, 71, 13, 10, 26, 10];
    png_chunk(&mut out, b"IHDR", &header);
    png_chunk(&mut out, b"IDAT", &zlib_stored(&rows));
    png_chunk(&mut out, b"IEND", &[]);
    out
}

fn blend(surface: &mut Surface, x: i64, y: i64, color: Color, copy: bool) {
    if x < 0 || y < 0 || x >= surface.width as i64 || y >= surface.height as i64 {
        return;
    }
    let offset = ((y * surface.width as i64 + x) * 4) as usize;
    if offset + 3 >= surface.pixels.len() {
        return;
    }
    let source_alpha = if copy { 1.0 } else { color[3] };
    let target_alpha = surface.pixels[offset + 3] as f64 / 255.0;
    let out_alpha = if copy {
        color[3]
    } else {
        source_alpha + target_alpha * (1.0 - source_alpha)
    };
    for channel in 0..3 {
        let source = color[channel];
        let target = surface.pixels[offset + channel] as f64;
        let mixed = if copy {
            source
        } else {
            (source * source_alpha + target * target_alpha * (1.0 - source_alpha)) / out_alpha
        };
        surface.pixels[offset + channel] = if out_alpha == 0.0 {
            0
        } else {
            clamp_u8(js_round(mixed))
        };
    }
    surface.pixels[offset + 3] = clamp_u8(js_round(out_alpha * 255.0));
}

fn context_id<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    args: &v8::FunctionCallbackArguments<'s>,
) -> Result<ObjId, Throw> {
    let id = host::this_obj(scope, args)?;
    host::data_ref::<Context2d, _>(id, |_| ())
        .ok_or_else(|| Throw::Type("Illegal invocation".into()))?;
    Ok(id)
}

fn context_ref<R>(id: ObjId, f: impl FnOnce(&Context2d) -> R) -> Result<R, Throw> {
    host::data_ref::<Context2d, _>(id, f).ok_or_else(|| Throw::Type("Illegal invocation".into()))
}

fn context_mut<R>(id: ObjId, f: impl FnOnce(&mut Context2d) -> R) -> Result<R, Throw> {
    host::data_mut::<Context2d, _>(id, f).ok_or_else(|| Throw::Type("Illegal invocation".into()))
}

fn record(context: ObjId, call: String) {
    let Ok(canvas) = context_ref(context, |state| state.canvas) else {
        return;
    };
    with_surface(canvas, |surface| surface.log.push(call));
}

fn mark_drawn(context: ObjId, call: String) {
    let Ok(canvas) = context_ref(context, |state| state.canvas) else {
        return;
    };
    with_surface(canvas, |surface| {
        surface.log.push(call);
        surface.exact = false;
    });
}

fn next_name(realm: RealmId, prefix: &str) -> String {
    let count = NAMES.with(|names| {
        let mut names = names.borrow_mut();
        let entry = names.entry(realm).or_insert(0);
        *entry += 1;
        *entry
    });
    format!("{prefix}{count}")
}

fn attribute_value<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    attributes: Option<v8::Local<'s, v8::Object>>,
    name: &str,
) -> Option<v8::Local<'s, v8::Value>> {
    get_prop(scope, attributes?, name)
}

fn create_2d<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    owner: ObjId,
    attributes: Option<v8::Local<'s, v8::Object>>,
) -> ObjId {
    let offscreen = host::data_ref::<OffscreenData, _>(owner, |_| ()).is_some();
    let alpha = !attribute_value(scope, attributes, "alpha")
        .map(|value| value.is_false())
        .unwrap_or(false);
    let color_space_value = attribute_value(scope, attributes, "colorSpace");
    let color_space = if color_space_value
        .map(|value| value.is_string() && value.to_rust_string_lossy(scope) == "display-p3")
        .unwrap_or(false)
    {
        "display-p3"
    } else {
        "srgb"
    };
    let color_type_value = attribute_value(scope, attributes, "colorType");
    let color_type = if color_type_value
        .map(|value| value.is_string() && value.to_rust_string_lossy(scope) == "float16")
        .unwrap_or(false)
    {
        "float16"
    } else {
        "unorm8"
    };
    let will_read_frequently = attribute_value(scope, attributes, "willReadFrequently")
        .map(|value| value.is_true())
        .unwrap_or(false);
    let settings = Settings {
        alpha,
        color_space,
        color_type,
        will_read_frequently,
    };
    with_surface(owner, |surface| {
        surface
            .log
            .push(format!("context2d({alpha},{color_space},{color_type})"))
    });
    let realm = host::realm_of_context(scope);
    let state = Context2d {
        canvas: owner,
        settings,
        values: Context2d::defaults(),
        matrix: IDENTITY,
        clipped: false,
        line_dash: Vec::new(),
        stack: Vec::new(),
        emoji: Vec::new(),
    };
    let iface = if offscreen {
        "OffscreenCanvasRenderingContext2D"
    } else {
        "CanvasRenderingContext2D"
    };
    let object = host::wrap_new(scope, Backing::Data(Box::new(state)), realm, iface);
    host::obj_id(scope, object).unwrap_or(0)
}

fn get_context<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    owner: ObjId,
    args: &v8::FunctionCallbackArguments<'s>,
) -> Result<v8::Local<'s, v8::Value>, Throw> {
    let requested = string_of(scope, args.get(0))?;
    let kind = if requested == "experimental-webgl" {
        "webgl".to_string()
    } else {
        requested
    };
    if let Some((bound, context)) = CONTEXTS.with(|contexts| contexts.borrow().get(&owner).cloned())
    {
        if bound != kind {
            return Ok(v8::null(scope).into());
        }
        return Ok(object_or_null(scope, context));
    }
    let attributes = if is_plain_object(args.get(1)) {
        args.get(1).to_object(scope)
    } else {
        None
    };
    let context = match kind.as_str() {
        "2d" => create_2d(scope, owner, attributes),
        "webgl" => crate::impls::webgl::create_context(scope, owner, false, attributes),
        "webgl2" => crate::impls::webgl::create_context(scope, owner, true, attributes),
        _ => return Ok(v8::null(scope).into()),
    };
    CONTEXTS.with(|contexts| contexts.borrow_mut().insert(owner, (kind, context)));
    Ok(object_or_null(scope, context))
}

fn object_or_null<'s>(scope: &mut v8::PinScope<'s, '_>, id: ObjId) -> v8::Local<'s, v8::Value> {
    match host::wrapper(scope, id) {
        Some(object) => object.into(),
        None => v8::null(scope).into(),
    }
}

fn dict_text<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    dict: v8::Local<'s, v8::Value>,
    name: &str,
) -> Option<String> {
    let value = dict_member(scope, dict, name)?;
    if value.is_null() {
        return None;
    }
    Some(value.to_rust_string_lossy(scope))
}

h!(context_canvas(scope, args, rv) {
  let id = context_id(scope, args)?;
  let canvas = context_ref(id, |state| state.canvas)?;
  let value = owner_value(scope, canvas);
  rv.set(value);
  Ok(())
});

h!(context_get(scope, args, rv) {
  let id = context_id(scope, args)?;
  let property = member_name(args);
  let value = context_ref(id, |state| PROPERTIES.iter().position(|(name, _)| *name == property).map(|index| state.values[index].clone()))?;
  match value {
    Some(StateValue::Number(number)) => rv.set_double(number),
    Some(StateValue::Text(text)) => rv.set(v8_str(scope, &text).into()),
    Some(StateValue::Flag(flag)) => rv.set_bool(flag),
    Some(StateValue::Paint(paint, _)) => match host::wrapper(scope, paint) {
      Some(object) => rv.set(object.into()),
      None => rv.set_null(),
    },
    None => rv.set_undefined(),
  }
  Ok(())
});

h!(context_set(scope, args, rv) {
  let id = context_id(scope, args)?;
  let property = member_name(args);
  let Some(index) = PROPERTIES.iter().position(|(name, _)| *name == property) else { return Ok(()) };
  let value = args.get(0);
  let next = match property.as_str() {
    "fillStyle" | "strokeStyle" => {
      let paint = if is_plain_object(value) { object_id(scope, value).and_then(|paint| paint_name(paint).map(|name| (paint, name))) } else { None };
      match paint {
        Some((paint, name)) => StateValue::Paint(paint, name),
        None => {
          let text = string_of(scope, value)?;
          match parse_color(&text) {
            Some(color) => StateValue::Text(serialize_color(color)),
            None if looks_like_color(&text) => StateValue::Text(text),
            None => return Ok(()),
          }
        }
      }
    }
    "shadowColor" => {
      let text = string_of(scope, value)?;
      match parse_color(&text) {
        Some(color) => StateValue::Text(serialize_color(color)),
        None => return Ok(()),
      }
    }
    _ => match PROPERTIES[index].1 {
      Initial::Number(_) => {
        let number = number_of(scope, value)?;
        let rejected = !number.is_finite() || (property == "globalAlpha" && !(0.0..=1.0).contains(&number)) || ((property == "lineWidth" || property == "miterLimit") && number <= 0.0) || (property == "shadowBlur" && number < 0.0);
        if rejected {
          return Ok(());
        }
        StateValue::Number(number)
      }
      Initial::Flag(_) => StateValue::Flag(value.boolean_value(scope)),
      Initial::Text(_) => {
        let text = string_of(scope, value)?;
        if allowed_values(&property).map(|allowed| !allowed.contains(&text.as_str())).unwrap_or(false) {
          return Ok(());
        }
        if property == "font" && !font_shorthand_valid(&text) {
          return Ok(());
        }
        StateValue::Text(text)
      }
    },
  };
  let described = next.describe();
  context_mut(id, |state| state.values[index] = next)?;
  record(id, format!("{property}={described}"));
  Ok(())
});

h!(get_context_attributes(scope, args, rv) {
  let id = context_id(scope, args)?;
  let settings = context_ref(id, |state| state.settings)?;
  let object = v8::Object::new(scope);
  let alpha = v8::Boolean::new(scope, settings.alpha).into();
  set_prop(scope, object, "alpha", alpha);
  let color_space = v8_str(scope, settings.color_space).into();
  set_prop(scope, object, "colorSpace", color_space);
  let color_type = v8_str(scope, settings.color_type).into();
  set_prop(scope, object, "colorType", color_type);
  let desynchronized = v8::Boolean::new(scope, false).into();
  set_prop(scope, object, "desynchronized", desynchronized);
  let frequently = v8::Boolean::new(scope, settings.will_read_frequently).into();
  set_prop(scope, object, "willReadFrequently", frequently);
  rv.set(object.into());
  Ok(())
});

h!(is_context_lost(scope, args, rv) {
  context_id(scope, args)?;
  rv.set_bool(false);
  Ok(())
});

h!(save(scope, args, rv) {
  let id = context_id(scope, args)?;
  context_mut(id, |state| {
    let saved = Saved { values: state.values.clone(), matrix: state.matrix, clipped: state.clipped, line_dash: state.line_dash.clone() };
    state.stack.push(saved);
  })?;
  record(id, "save()".into());
  Ok(())
});

h!(restore(scope, args, rv) {
  let id = context_id(scope, args)?;
  let restored = context_mut(id, |state| match state.stack.pop() {
    Some(saved) => {
      state.values = saved.values;
      state.matrix = saved.matrix;
      state.clipped = saved.clipped;
      state.line_dash = saved.line_dash;
      true
    }
    None => false,
  })?;
  if restored {
    record(id, "restore()".into());
  }
  Ok(())
});

h!(reset(scope, args, rv) {
  let id = context_id(scope, args)?;
  let canvas = context_mut(id, |state| {
    state.values = Context2d::defaults();
    state.matrix = IDENTITY;
    state.clipped = false;
    state.line_dash.clear();
    state.stack.clear();
    state.canvas
  })?;
  with_surface(canvas, |surface| *surface = Surface::new(surface.width as f64, surface.height as f64));
  Ok(())
});

fn multiply(matrix: [f64; 6], factors: &[f64]) -> [f64; 6] {
    let get = |index: usize, fallback: f64| factors.get(index).copied().unwrap_or(fallback);
    let (a, b, c, d, e, f) = (
        get(0, 1.0),
        get(1, 0.0),
        get(2, 0.0),
        get(3, 1.0),
        get(4, 0.0),
        get(5, 0.0),
    );
    let [ma, mb, mc, md, me, mf] = matrix;
    [
        ma * a + mc * b,
        mb * a + md * b,
        ma * c + mc * d,
        mb * c + md * d,
        ma * e + mc * f + me,
        mb * e + md * f + mf,
    ]
}

fn apply_transform(id: ObjId, call: String, factors: &[f64]) -> Result<(), Throw> {
    context_mut(id, |state| state.matrix = multiply(state.matrix, factors))?;
    record(id, call);
    Ok(())
}

h!(scale(scope, args, rv) {
  let id = context_id(scope, args)?;
  let x = number_of(scope, args.get(0))?;
  let y = number_of(scope, args.get(1))?;
  let call = format!("scale({},{})", string_of(scope, args.get(0))?, string_of(scope, args.get(1))?);
  apply_transform(id, call, &[x, 0.0, 0.0, y, 0.0, 0.0])
});

h!(rotate(scope, args, rv) {
  let id = context_id(scope, args)?;
  let radians = number_of(scope, args.get(0))?;
  let cos = pristine_number(scope, "cos", &[radians]);
  let sin = pristine_number(scope, "sin", &[radians]);
  let call = format!("rotate({})", string_of(scope, args.get(0))?);
  apply_transform(id, call, &[cos, sin, -sin, cos, 0.0, 0.0])
});

h!(translate(scope, args, rv) {
  let id = context_id(scope, args)?;
  let x = number_of(scope, args.get(0))?;
  let y = number_of(scope, args.get(1))?;
  let call = format!("translate({},{})", string_of(scope, args.get(0))?, string_of(scope, args.get(1))?);
  apply_transform(id, call, &[1.0, 0.0, 0.0, 1.0, x, y])
});

h!(transform(scope, args, rv) {
  let id = context_id(scope, args)?;
  let call = format!("transform({})", join_args(scope, args, 0)?);
  let factors = numbers_of(scope, args, 0)?;
  apply_transform(id, call, &factors)
});

h!(set_transform(scope, args, rv) {
  let id = context_id(scope, args)?;
  let first = args.get(0);
  let values: Vec<f64> = if is_plain_object(first) {
    let object = first.to_object(scope).ok_or(Throw::Pending)?;
    let mut values = Vec::new();
    for name in ["a", "b", "c", "d", "e", "f"] {
      let value = get_prop(scope, object, name).ok_or(Throw::Pending)?;
      values.push(number_of(scope, value)?);
    }
    values
  } else if args.length() >= 6 {
    let mut values = Vec::new();
    for index in 0..6 {
      values.push(number_of(scope, args.get(index))?);
    }
    values
  } else {
    IDENTITY.to_vec()
  };
  let matrix = [values[0], values[1], values[2], values[3], values[4], values[5]];
  context_mut(id, |state| state.matrix = matrix)?;
  record(id, format!("setTransform({})", values.iter().map(|value| js_number(*value)).collect::<Vec<_>>().join(",")));
  Ok(())
});

h!(reset_transform(scope, args, rv) {
  let id = context_id(scope, args)?;
  context_mut(id, |state| state.matrix = IDENTITY)?;
  record(id, "resetTransform()".into());
  Ok(())
});

fn construct_dom_matrix<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    matrix: &[f64; 6],
) -> Option<v8::Local<'s, v8::Value>> {
    let iface = crate::bindings::iface_id("DOMMatrix")?;
    let constructor = crate::bindings::interface_object(scope, iface)?;
    let values: Vec<v8::Local<v8::Value>> = matrix
        .iter()
        .map(|value| v8::Number::new(scope, *value).into())
        .collect();
    let array: v8::Local<v8::Value> = v8::Array::new_with_elements(scope, &values).into();
    v8::tc_scope!(let tc, scope);
    let created = constructor.new_instance(tc, &[array]);
    created.map(|object| v8::Local::<v8::Value>::from(v8::Local::new(tc, object)))
}

h!(get_transform(scope, args, rv) {
  let id = context_id(scope, args)?;
  let matrix = context_ref(id, |state| state.matrix)?;
  if let Some(object) = construct_dom_matrix(scope, &matrix) {
    rv.set(object);
    return Ok(());
  }
  let object = v8::Object::new(scope);
  for (name, value) in ["a", "b", "c", "d", "e", "f"].iter().zip(matrix) {
    let number = v8::Number::new(scope, value).into();
    set_prop(scope, object, name, number);
  }
  let flag = v8::Boolean::new(scope, true).into();
  set_prop(scope, object, "is2D", flag);
  rv.set(object.into());
  Ok(())
});

fn create_gradient<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    args: &v8::FunctionCallbackArguments<'s>,
    rv: &mut v8::ReturnValue<'s, v8::Value>,
    kind: &str,
) -> crate::bindings::Res {
    let id = context_id(scope, args)?;
    let realm = host::realm_of_context(scope);
    let name = next_name(realm, "gradient");
    let call = format!(
        "{name}=create{kind}Gradient({})",
        join_args(scope, args, 0)?
    );
    let object = host::wrap_new(
        scope,
        Backing::Data(Box::new(Gradient { name, context: id })),
        realm,
        "CanvasGradient",
    );
    record(id, call);
    rv.set(object.into());
    Ok(())
}

h!(create_linear_gradient(scope, args, rv) {
  create_gradient(scope, args, rv, "Linear")
});

h!(create_radial_gradient(scope, args, rv) {
  create_gradient(scope, args, rv, "Radial")
});

h!(create_conic_gradient(scope, args, rv) {
  create_gradient(scope, args, rv, "Conic")
});

h!(create_pattern(scope, args, rv) {
  let id = context_id(scope, args)?;
  let realm = host::realm_of_context(scope);
  let name = next_name(realm, "pattern");
  let call = format!("{name}=createPattern({},{})", describe(scope, args.get(0))?, string_of(scope, args.get(1))?);
  let object = host::wrap_new(scope, Backing::Data(Box::new(Pattern { name })), realm, "CanvasPattern");
  record(id, call);
  rv.set(object.into());
  Ok(())
});

h!(add_color_stop(scope, args, rv) {
  let id = host::this_obj(scope, args)?;
  let (name, context) = host::data_ref::<Gradient, _>(id, |gradient| (gradient.name.clone(), gradient.context)).ok_or_else(|| Throw::Type("Illegal invocation".into()))?;
  let offset = number_of(scope, args.get(0))?;
  let offset_text = string_of(scope, args.get(0))?;
  if !(0.0..=1.0).contains(&offset) {
    return Err(Throw::Dom("IndexSizeError", format!("Failed to execute 'addColorStop' on 'CanvasGradient': The provided value ({offset_text}) is outside the range (0.0, 1.0).")));
  }
  let color = string_of(scope, args.get(1))?;
  record(context, format!("{name}.addColorStop({offset_text},{color})"));
  Ok(())
});

h!(pattern_set_transform(scope, args, rv) {
  Ok(())
});

h!(logged_method(scope, args, rv) {
  let id = context_id(scope, args)?;
  let method = member_name(args);
  let call = format!("{method}({})", describe_args(scope, args)?);
  match method.as_str() {
    "clip" => context_mut(id, |state| state.clipped = true)?,
    "setLineDash" => {
      let dash = dash_values(scope, args.get(0))?;
      context_mut(id, |state| state.line_dash = dash)?;
    }
    _ => {}
  }
  if matches!(method.as_str(), "fill" | "stroke" | "strokeRect" | "fillText" | "strokeText") {
    mark_drawn(id, call);
  } else {
    record(id, call);
  }
  if method == "fillText" && args.length() >= 3 {
    let text = string_of(scope, args.get(0))?;
    if has_emoji(scope, &text) {
      let x = number_of(scope, args.get(1))?;
      let y = number_of(scope, args.get(2))?;
      context_mut(id, |state| {
        let font_size = font_pixel_size(&state.text("font"));
        state.emoji.push(EmojiDraw { text, x, y, font_size });
      })?;
    }
  }
  Ok(())
});

fn dash_values<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    value: v8::Local<'s, v8::Value>,
) -> Result<Vec<f64>, Throw> {
    if value.is_string() {
        let text = value.to_rust_string_lossy(scope);
        return Ok(text
            .chars()
            .map(|character| decimal_number(&character.to_string()))
            .collect());
    }
    if !value.is_object() {
        let shown = string_of(scope, value)?;
        return Err(Throw::Type(format!(
            "{shown} is not iterable (cannot read property Symbol(Symbol.iterator))"
        )));
    }
    let object = value.to_object(scope).ok_or(Throw::Pending)?;
    let length_value = get_prop(scope, object, "length").ok_or(Throw::Pending)?;
    let length = to_uint32(number_of(scope, length_value)?);
    let mut values = Vec::new();
    for index in 0..length {
        let item = object.get_index(scope, index).ok_or(Throw::Pending)?;
        values.push(number_of(scope, item)?);
    }
    Ok(values)
}

h!(get_line_dash(scope, args, rv) {
  let id = context_id(scope, args)?;
  let dash = context_ref(id, |state| state.line_dash.clone())?;
  let values: Vec<v8::Local<v8::Value>> = dash.iter().map(|value| v8::Number::new(scope, *value).into()).collect();
  rv.set(v8::Array::new_with_elements(scope, &values).into());
  Ok(())
});

h!(is_point_in(scope, args, rv) {
  context_id(scope, args)?;
  rv.set_bool(false);
  Ok(())
});

fn rect_numbers(numbers: &[f64]) -> [f64; 4] {
    [0, 1, 2, 3].map(|index| numbers.get(index).copied().unwrap_or(f64::NAN))
}

h!(fill_rect(scope, args, rv) {
  let id = context_id(scope, args)?;
  let numbers = numbers_of(scope, args, 0)?;
  let call = format!("fillRect({})", join_args(scope, args, 0)?);
  let [x, y, width, height] = rect_numbers(&numbers);
  let (color, plain, mode, canvas, offset_x, offset_y) = context_ref(id, |state| {
    let color = match state.value("fillStyle") {
      StateValue::Text(text) => parse_color(text),
      _ => None,
    };
    (color, state.plain(), state.text("globalCompositeOperation"), state.canvas, state.matrix[4], state.matrix[5])
  })?;
  let Some(color) = color.filter(|_| plain && (mode == "source-over" || mode == "copy") && [x, y, width, height].iter().all(|value| is_integer(*value))) else {
    mark_drawn(id, call);
    return Ok(());
  };
  record(id, call);
  with_surface(canvas, |surface| {
    let left = x + offset_x;
    let top = y + offset_y;
    if color[3] >= 1.0 && left <= 0.0 && top <= 0.0 && left + width >= surface.width as f64 && top + height >= surface.height as f64 {
      surface.exact = true;
    }
    let row_start = top.max(0.0).min(surface.height as f64) as i64;
    let row_end = (top + height).min(surface.height as f64).max(0.0) as i64;
    let column_start = left.max(0.0).min(surface.width as f64) as i64;
    let column_end = (left + width).min(surface.width as f64).max(0.0) as i64;
    for row in row_start..row_end {
      for column in column_start..column_end {
        blend(surface, column, row, color, mode == "copy");
      }
    }
  });
  Ok(())
});

h!(clear_rect(scope, args, rv) {
  let id = context_id(scope, args)?;
  let numbers = numbers_of(scope, args, 0)?;
  let [x, y, width, height] = rect_numbers(&numbers);
  let call = format!("clearRect({})", join_args(scope, args, 0)?);
  let (matrix, clipped, canvas) = context_ref(id, |state| (state.matrix, state.clipped, state.canvas))?;
  let [a, b, c, d, e, f] = matrix;
  if a != 1.0 || b != 0.0 || c != 0.0 || d != 1.0 || clipped || ![x + e, y + f, width, height].iter().all(|value| is_integer(*value)) {
    mark_drawn(id, call);
    return Ok(());
  }
  let left = x + e;
  let top = y + f;
  let full = with_surface(canvas, |surface| {
    if left <= 0.0 && top <= 0.0 && left + width >= surface.width as f64 && top + height >= surface.height as f64 {
      *surface = Surface::new(surface.width as f64, surface.height as f64);
      return true;
    }
    false
  });
  if full {
    return Ok(());
  }
  record(id, call);
  with_surface(canvas, |surface| {
    if !surface.exact {
      return;
    }
    let row_start = top.max(0.0).min(surface.height as f64) as i64;
    let row_end = (top + height).min(surface.height as f64).max(0.0) as i64;
    let column_start = left.max(0.0) as i64;
    let column_end = (left + width).min(surface.width as f64).max(0.0) as i64;
    for row in row_start..row_end {
      let start = ((row * surface.width as i64 + column_start) * 4) as usize;
      let end = ((row * surface.width as i64 + column_end) * 4) as usize;
      if start < end && end <= surface.pixels.len() {
        surface.pixels[start..end].fill(0);
      }
    }
  });
  Ok(())
});

h!(draw_image(scope, args, rv) {
  let id = context_id(scope, args)?;
  let image = args.get(0);
  let source = if is_plain_object(image) { object_id(scope, image) } else { None };
  let source = source.filter(|source| attached(*source, |_| ()).is_some());
  let call = format!("drawImage({})", describe_args(scope, args)?);
  let (canvas, plain, mode, offset_x, offset_y) = context_ref(id, |state| (state.canvas, state.plain(), state.text("globalCompositeOperation"), state.matrix[4], state.matrix[5]))?;
  let target_exact = with_surface(canvas, |surface| surface.exact);
  let offsets = numbers_of(scope, args, 1)?;
  let Some(source) = source else {
    mark_drawn(id, call);
    return Ok(());
  };
  let (source_width, source_height) = attached(source, |surface| (surface.width as f64, surface.height as f64)).unwrap_or((0.0, 0.0));
  let unscaled = offsets.len() == 2 || (offsets.len() == 4 && offsets[2] == source_width && offsets[3] == source_height);
  let usable = unscaled && plain && target_exact && mode == "source-over" && offsets.len() >= 2 && is_integer(offsets[0]) && is_integer(offsets[1]) && attached(source, resolve).unwrap_or(false);
  if !usable {
    mark_drawn(id, call);
    return Ok(());
  }
  record(id, call);
  let Some(copy) = attached(source, |surface| surface.clone()) else { return Ok(()) };
  let left = (offsets[0] + offset_x) as i64;
  let top = (offsets[1] + offset_y) as i64;
  with_surface(canvas, |surface| {
    for row in 0..copy.height as i64 {
      for column in 0..copy.width as i64 {
        let from = ((row * copy.width as i64 + column) * 4) as usize;
        let pixel = |index: usize| copy.pixels.get(from + index).copied().unwrap_or(0) as f64;
        blend(surface, left + column, top + row, [pixel(0), pixel(1), pixel(2), pixel(3) / 255.0], false);
      }
    }
  });
  Ok(())
});

fn image_data_fields<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    value: v8::Local<'s, v8::Value>,
) -> Option<(f64, f64, v8::Local<'s, v8::Value>)> {
    let id = object_id(scope, value)?;
    let (width, height, data) = host::data_ref::<ImageDataFields, _>(id, |fields| {
        (fields.width, fields.height, fields.data.clone())
    })?;
    Some((width, height, v8::Local::new(scope, &data)))
}

fn clamped_array<'s>(scope: &mut v8::PinScope<'s, '_>, bytes: &[u8]) -> v8::Local<'s, v8::Value> {
    let buffer = crate::impls::frames::new_array_buffer(scope, bytes);
    v8::Uint8ClampedArray::new(scope, buffer, 0, bytes.len())
        .map(Into::into)
        .unwrap_or_else(|| v8::undefined(scope).into())
}

fn float_array<'s>(scope: &mut v8::PinScope<'s, '_>, values: &[f32]) -> v8::Local<'s, v8::Value> {
    let bytes: Vec<u8> = values
        .iter()
        .flat_map(|value| value.to_le_bytes())
        .collect();
    let buffer = crate::impls::frames::new_array_buffer(scope, &bytes);
    v8::Float32Array::new(scope, buffer, 0, values.len())
        .map(Into::into)
        .unwrap_or_else(|| v8::undefined(scope).into())
}

fn pixel_bytes<'s>(scope: &mut v8::PinScope<'s, '_>, value: v8::Local<'s, v8::Value>) -> Vec<u8> {
    if (value.is_uint8_clamped_array() || value.is_uint8_array())
        && let Ok(view) = v8::Local::<v8::ArrayBufferView>::try_from(value)
    {
        let mut out = vec![0u8; view.byte_length()];
        view.copy_contents(&mut out);
        return out;
    }
    let Some(object) = as_object(scope, value) else {
        return Vec::new();
    };
    let length = get_prop(scope, object, "length")
        .and_then(|length| length.number_value(scope))
        .map(to_uint32)
        .unwrap_or(0);
    (0..length)
        .map(|index| {
            object
                .get_index(scope, index)
                .and_then(|item| item.number_value(scope))
                .map(clamp_u8)
                .unwrap_or(0)
        })
        .collect()
}

fn create_image_data<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    width: f64,
    height: f64,
    data: v8::Local<'s, v8::Value>,
    color_space: &str,
    pixel_format: &str,
) -> v8::Local<'s, v8::Object> {
    let realm = host::realm_of_context(scope);
    let fields = ImageDataFields {
        width,
        height,
        data: v8::Global::new(scope, data),
        color_space: color_space.to_string(),
        pixel_format: pixel_format.to_string(),
    };
    host::wrap_new(scope, Backing::Data(Box::new(fields)), realm, "ImageData")
}

fn allocation_guard(width: f64, height: f64, method: &str) -> Result<(), Throw> {
    if width * height * 4.0 > 2147483647.0 {
        return Err(Throw::Range(format!(
            "Failed to execute '{method}' on 'CanvasRenderingContext2D': Out of memory at ImageData creation"
        )));
    }
    Ok(())
}

h!(create_image_data_method(scope, args, rv) {
  let id = context_id(scope, args)?;
  let first = args.get(0);
  let like = if is_plain_object(first) { image_data_fields(scope, first) } else { None };
  let (width, height) = match like {
    Some((width, height, _)) => (to_uint32(width.abs()), to_uint32(height.abs())),
    None => {
      let width = number_of(scope, first)?;
      let height = number_of(scope, args.get(1))?;
      (to_uint32(width.abs()), to_uint32(height.abs()))
    }
  };
  if width == 0 || height == 0 {
    return Err(Throw::Dom("IndexSizeError", "Failed to execute 'createImageData' on 'CanvasRenderingContext2D': The source width is 0.".into()));
  }
  allocation_guard(width as f64, height as f64, "createImageData")?;
  let color_space = context_ref(id, |state| state.settings.color_space)?;
  let data = clamped_array(scope, &vec![0u8; width as usize * height as usize * 4]);
  let object = create_image_data(scope, width as f64, height as f64, data, color_space, "rgba-unorm8");
  rv.set(object.into());
  Ok(())
});

fn overlap(start: f64, end: f64, cell_start: f64) -> f64 {
    (end.min(cell_start + 1.0) - start.max(cell_start)).max(0.0)
}

fn mean_color(glyph: &str) -> [f64; 3] {
    let characters: Vec<char> = glyph.chars().collect();
    let recorded = |key: &str, fallback: [f64; 3]| {
        crate::machine::value("emojiColors")
            .and_then(|colors| colors[key].as_array())
            .filter(|rgb| rgb.len() == 3)
            .map(|rgb| {
                [
                    rgb[0].as_f64().unwrap_or(fallback[0]),
                    rgb[1].as_f64().unwrap_or(fallback[1]),
                    rgb[2].as_f64().unwrap_or(fallback[2]),
                ]
            })
            .unwrap_or(fallback)
    };
    if characters.len() == 2
        && characters
            .iter()
            .all(|character| ('\u{1f1e6}'..='\u{1f1ff}').contains(character))
    {
        return recorded("flag", [150.0, 104.0, 122.0]);
    }
    recorded("face", [247.0, 190.0, 60.0])
}

fn paint_emoji<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    draws: &[(String, f64, f64, f64)],
    left: f64,
    top: f64,
    width: i64,
    height: i64,
    set: &mut dyn FnMut(usize, [f64; 3], f64),
) {
    let metrics = crate::impls::text_metrics::emoji_strike();
    for (text, x, y, font_size) in draws {
        let scale = font_size / metrics.size;
        let mut pen_x = *x;
        for segment in graphemes(scope, text) {
            if !has_emoji(scope, &segment) {
                continue;
            }
            let color = mean_color(&segment);
            let glyph_top = y - metrics.ascent * scale;
            let glyph_bottom = y + metrics.descent * scale;
            let glyph_right = pen_x + metrics.advance * scale;
            for row in 0..height {
                for column in 0..width {
                    let coverage = overlap(pen_x, glyph_right, left + column as f64)
                        * overlap(glyph_top, glyph_bottom, top + row as f64);
                    if coverage <= 0.0 {
                        continue;
                    }
                    set(
                        ((row * width + column) * 4) as usize,
                        color,
                        js_round(255.0 * coverage.min(1.0)),
                    );
                }
            }
            pen_x = glyph_right;
        }
    }
}

h!(get_image_data(scope, args, rv) {
  let id = context_id(scope, args)?;
  need(args, 4, "getImageData", "CanvasRenderingContext2D")?;
  let mut rect = [0.0f64; 4];
  for (index, slot) in rect.iter_mut().enumerate() {
    let number = number_of(scope, args.get(index as i32))?.trunc();
    *slot = if number.is_nan() { 0.0 } else { number };
  }
  let [raw_x, raw_y, _, _] = rect;
  let [mut x, mut y, mut width, mut height] = rect;
  if width == 0.0 || height == 0.0 {
    return Err(Throw::Dom("IndexSizeError", format!("Failed to execute 'getImageData' on 'CanvasRenderingContext2D': The source {} is 0.", if width == 0.0 { "width" } else { "height" })));
  }
  if width < 0.0 {
    x += width;
    width = -width;
  }
  if height < 0.0 {
    y += height;
    height = -height;
  }
  allocation_guard(width, height, "getImageData")?;
  let settings_value = args.get(4);
  let (canvas, settings) = context_ref(id, |state| (state.canvas, state.settings))?;
  let color_space = dict_text(scope, settings_value, "colorSpace").unwrap_or_else(|| settings.color_space.to_string());
  let pixel_format = dict_text(scope, settings_value, "pixelFormat").unwrap_or_else(|| if settings.color_type == "float16" { "rgba-float16".into() } else { "rgba-unorm8".into() });
  let mut result = with_surface(canvas, |surface| read_surface(surface, x as i64, y as i64, width as i64, height as i64, &color_space, &pixel_format));
  let draws: Vec<(String, f64, f64, f64)> = context_ref(id, |state| state.emoji.iter().map(|draw| (draw.text.clone(), draw.x, draw.y, draw.font_size)).collect())?;
  let blank = match &result {
    ReadResult::Bytes(bytes) => bytes.iter().all(|value| *value == 0),
    ReadResult::Floats(values) => values.iter().all(|value| *value == 0.0),
  };
  if !draws.is_empty() && blank {
    match &mut result {
      ReadResult::Bytes(bytes) => paint_emoji(scope, &draws, raw_x, raw_y, width as i64, height as i64, &mut |offset, color, alpha| {
        if offset + 3 < bytes.len() {
          bytes[offset] = color[0] as u8;
          bytes[offset + 1] = color[1] as u8;
          bytes[offset + 2] = color[2] as u8;
          bytes[offset + 3] = bytes[offset + 3].max(clamp_u8(alpha));
        }
      }),
      ReadResult::Floats(values) => paint_emoji(scope, &draws, raw_x, raw_y, width as i64, height as i64, &mut |offset, color, alpha| {
        if offset + 3 < values.len() {
          values[offset] = color[0] as f32;
          values[offset + 1] = color[1] as f32;
          values[offset + 2] = color[2] as f32;
          values[offset + 3] = values[offset + 3].max(alpha as f32);
        }
      }),
    }
  }
  let data = match &result {
    ReadResult::Bytes(bytes) => clamped_array(scope, bytes),
    ReadResult::Floats(values) => float_array(scope, values),
  };
  let object = create_image_data(scope, width, height, data, &color_space, &pixel_format);
  rv.set(object.into());
  Ok(())
});

h!(put_image_data(scope, args, rv) {
  let id = context_id(scope, args)?;
  let first = args.get(0);
  let fields = if is_plain_object(first) { image_data_fields(scope, first) } else { None };
  let Some((width, height, data)) = fields else {
    return Err(Throw::Type("Failed to execute 'putImageData' on 'CanvasRenderingContext2D': parameter 1 is not of type 'ImageData'.".into()));
  };
  let left = number_of(scope, args.get(1))?.trunc();
  let top = number_of(scope, args.get(2))?.trunc();
  let call = format!("putImageData({}x{},{},{})", js_number(width), js_number(height), js_number(left), js_number(top));
  let canvas = context_ref(id, |state| state.canvas)?;
  let usable = with_surface(canvas, |surface| surface.exact || resolve(surface));
  if !usable {
    mark_drawn(id, call);
    return Ok(());
  }
  record(id, call);
  let bytes = pixel_bytes(scope, data);
  if left.is_nan() || top.is_nan() {
    return Ok(());
  }
  with_surface(canvas, |surface| {
    let rows = height.max(0.0).min(MAX_PIXELS as f64) as i64;
    let columns = width.max(0.0).min(MAX_PIXELS as f64) as i64;
    for row in 0..rows {
      for column in 0..columns {
        let target_x = left as i64 + column;
        let target_y = top as i64 + row;
        if target_x < 0 || target_y < 0 || target_x >= surface.width as i64 || target_y >= surface.height as i64 {
          continue;
        }
        let from = ((row * columns + column) * 4) as usize;
        let to = ((target_y * surface.width as i64 + target_x) * 4) as usize;
        for channel in 0..4 {
          if let (Some(value), true) = (bytes.get(from + channel), to + channel < surface.pixels.len()) {
            surface.pixels[to + channel] = *value;
          }
        }
      }
    }
  });
  Ok(())
});

h!(measure_text(scope, args, rv) {
  let id = context_id(scope, args)?;
  let text = string_of(scope, args.get(0))?;
  let font = context_ref(id, |state| state.text("font"))?;
  let object = crate::impls::text_metrics::measure_text(scope, &font, &text);
  rv.set(object.into());
  Ok(())
});

fn this_canvas<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    args: &v8::FunctionCallbackArguments<'s>,
) -> Result<ObjId, Throw> {
    let id = host::this_obj(scope, args)?;
    is_canvas_element(id).ok_or_else(|| Throw::Type("Illegal invocation".into()))?;
    Ok(id)
}

h!(canvas_width(scope, args, rv) {
  let id = this_canvas(scope, args)?;
  rv.set_uint32(owner_size(id).0);
  Ok(())
});

h!(canvas_height(scope, args, rv) {
  let id = this_canvas(scope, args)?;
  rv.set_uint32(owner_size(id).1);
  Ok(())
});

fn set_canvas_dimension<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    args: &v8::FunctionCallbackArguments<'s>,
    name: &str,
    fallback: u32,
) -> crate::bindings::Res {
    let id = this_canvas(scope, args)?;
    let node = host::node_of_obj(id).ok_or_else(|| Throw::Type("Illegal invocation".into()))?;
    let value = arg_u32(scope, args, 0)?;
    let value = if value > 2147483647 { fallback } else { value };
    crate::impls::node::set_attribute_now(scope, node, name, &value.to_string());
    Ok(())
}

h!(set_canvas_width(scope, args, rv) {
  set_canvas_dimension(scope, args, "width", 300)
});

h!(set_canvas_height(scope, args, rv) {
  set_canvas_dimension(scope, args, "height", 150)
});

h!(canvas_get_context(scope, args, rv) {
  let id = this_canvas(scope, args)?;
  let context = get_context(scope, id, args)?;
  rv.set(context);
  Ok(())
});

h!(to_data_url(scope, args, rv) {
  let id = this_canvas(scope, args)?;
  let encoded = with_surface(id, |surface| if surface.width == 0 || surface.height == 0 { None } else { Some(encode_png(surface)) });
  match encoded {
    None => set_str(scope, rv, "data:,"),
    Some(bytes) => set_str(scope, rv, &format!("data:image/png;base64,{}", crate::impls::window::base64_encode(&bytes))),
  }
});

fn png_blob<'s>(scope: &mut v8::PinScope<'s, '_>, owner: ObjId) -> v8::Local<'s, v8::Object> {
    let bytes = with_surface(owner, encode_png);
    let realm = host::realm_of_context(scope);
    host::wrap_new(
        scope,
        Backing::Data(Box::new(crate::impls::misc::BlobData {
            bytes,
            kind: "image/png".into(),
        })),
        realm,
        "Blob",
    )
}

h!(to_blob(scope, args, rv) {
  let id = this_canvas(scope, args)?;
  let callback = args.get(0);
  if !callback.is_function() {
    return Err(Throw::Type("Failed to execute 'toBlob' on 'HTMLCanvasElement': parameter 1 is not of type 'BlobCallback'.".into()));
  }
  let blob = png_blob(scope, id);
  let realm = host::realm_of_context(scope);
  let blob_value: v8::Local<v8::Value> = blob.into();
  let timer = Timer { realm, callback: v8::Global::new(scope, callback), args: vec![v8::Global::new(scope, blob_value)], interval: None, nesting: 0 };
  host::add_timer(timer, 0.0);
  Ok(())
});

h!(transfer_control_to_offscreen(scope, args, rv) {
  this_canvas(scope, args)?;
  Err(Throw::Dom("InvalidStateError", "Failed to execute 'transferControlToOffscreen' on 'HTMLCanvasElement': Cannot transfer control from a canvas that has a rendering context.".into()))
});

h!(offscreen_constructor(scope, args, rv) {
  if args.length() < 2 {
    return Err(Throw::Type(format!("Failed to construct 'OffscreenCanvas': 2 arguments required, but only {} present.", args.length())));
  }
  let width = to_uint32(number_of(scope, args.get(0))?);
  let height = to_uint32(number_of(scope, args.get(1))?);
  host::adopt_this(scope, args.this(), Backing::Data(Box::new(OffscreenData { width, height })));
  Ok(())
});

fn this_offscreen<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    args: &v8::FunctionCallbackArguments<'s>,
) -> Result<ObjId, Throw> {
    let id = host::this_obj(scope, args)?;
    host::data_ref::<OffscreenData, _>(id, |_| ())
        .ok_or_else(|| Throw::Type("Illegal invocation".into()))?;
    Ok(id)
}

h!(offscreen_width(scope, args, rv) {
  let id = this_offscreen(scope, args)?;
  rv.set_uint32(owner_size(id).0);
  Ok(())
});

h!(offscreen_height(scope, args, rv) {
  let id = this_offscreen(scope, args)?;
  rv.set_uint32(owner_size(id).1);
  Ok(())
});

h!(set_offscreen_width(scope, args, rv) {
  let id = this_offscreen(scope, args)?;
  let value = to_uint32(number_of(scope, args.get(0))?);
  host::data_mut::<OffscreenData, _>(id, |data| data.width = value);
  Ok(())
});

h!(set_offscreen_height(scope, args, rv) {
  let id = this_offscreen(scope, args)?;
  let value = to_uint32(number_of(scope, args.get(0))?);
  host::data_mut::<OffscreenData, _>(id, |data| data.height = value);
  Ok(())
});

h!(offscreen_get_context(scope, args, rv) {
  let id = this_offscreen(scope, args)?;
  let context = get_context(scope, id, args)?;
  rv.set(context);
  Ok(())
});

fn create_bitmap<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    surface: Surface,
) -> v8::Local<'s, v8::Object> {
    let realm = host::realm_of_context(scope);
    let object = host::wrap_new(
        scope,
        Backing::Data(Box::new(BitmapData)),
        realm,
        "ImageBitmap",
    );
    if let Some(id) = host::obj_id(scope, object) {
        SURFACES.with(|surfaces| surfaces.borrow_mut().insert(id, surface));
    }
    object
}

h!(transfer_to_image_bitmap(scope, args, rv) {
  let id = this_offscreen(scope, args)?;
  let (width, height) = owner_size(id);
  ensure_surface(id);
  let surface = SURFACES.with(|surfaces| surfaces.borrow_mut().insert(id, Surface::new(width as f64, height as f64))).unwrap_or_else(|| Surface::new(width as f64, height as f64));
  let bitmap = create_bitmap(scope, surface);
  rv.set(bitmap.into());
  Ok(())
});

h!(convert_to_blob(scope, args, rv) {
  let id = this_offscreen(scope, args)?;
  let blob = png_blob(scope, id);
  let resolver = v8::PromiseResolver::new(scope).ok_or(Throw::Pending)?;
  resolver.resolve(scope, blob.into());
  rv.set(resolver.get_promise(scope).into());
  Ok(())
});

fn this_bitmap<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    args: &v8::FunctionCallbackArguments<'s>,
) -> Result<ObjId, Throw> {
    let id = host::this_obj(scope, args)?;
    host::data_ref::<BitmapData, _>(id, |_| ())
        .ok_or_else(|| Throw::Type("Illegal invocation".into()))?;
    attached(id, |_| ()).ok_or_else(|| Throw::Type("Illegal invocation".into()))?;
    Ok(id)
}

h!(bitmap_width(scope, args, rv) {
  let id = this_bitmap(scope, args)?;
  rv.set_uint32(attached(id, |surface| surface.width).unwrap_or(0));
  Ok(())
});

h!(bitmap_height(scope, args, rv) {
  let id = this_bitmap(scope, args)?;
  rv.set_uint32(attached(id, |surface| surface.height).unwrap_or(0));
  Ok(())
});

h!(bitmap_close(scope, args, rv) {
  let id = this_bitmap(scope, args)?;
  attached(id, |surface| *surface = Surface::new(0.0, 0.0));
  Ok(())
});

fn bitmap_source<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    source: v8::Local<'s, v8::Value>,
) -> Result<v8::Local<'s, v8::Object>, Throw> {
    if !is_plain_object(source) {
        return Err(Throw::Type("Failed to execute 'createImageBitmap' on 'Window': The provided value is not of type '(Blob or HTMLCanvasElement or HTMLImageElement or HTMLVideoElement or ImageBitmap or ImageData or OffscreenCanvas or SVGImageElement or VideoFrame)'.".into()));
    }
    if let Some((width, height, data)) = image_data_fields(scope, source) {
        let mut surface = Surface::new(width, height);
        let bytes = pixel_bytes(scope, data);
        let count = bytes.len().min(surface.pixels.len());
        surface.pixels[..count].copy_from_slice(&bytes[..count]);
        return Ok(create_bitmap(scope, surface));
    }
    let id = object_id(scope, source);
    let existing = match id {
        Some(id) if is_sized_owner(id) => {
            ensure_surface(id);
            Some(id)
        }
        Some(id) => attached(id, |_| ()).map(|_| id),
        None => None,
    };
    if let Some(owner) = existing {
        let empty =
            attached(owner, |surface| surface.width == 0 || surface.height == 0).unwrap_or(true);
        if empty {
            return Err(Throw::Dom(
                "InvalidStateError",
                "The source image could not be decoded.".into(),
            ));
        }
        let copy = attached(owner, |surface| {
            let mut copy = surface.clone();
            if resolve(surface) {
                copy.pixels = surface.pixels.clone();
                copy.exact = true;
            }
            copy
        });
        return Ok(create_bitmap(
            scope,
            copy.unwrap_or_else(|| Surface::new(0.0, 0.0)),
        ));
    }
    let object = source.to_object(scope).ok_or(Throw::Pending)?;
    let mut size = [0.0; 2];
    for (slot, names) in size
        .iter_mut()
        .zip([["naturalWidth", "width"], ["naturalHeight", "height"]])
    {
        for name in names {
            let value = get_prop(scope, object, name).ok_or(Throw::Pending)?;
            if !value.is_null_or_undefined() {
                *slot = number_of(scope, value)?;
                break;
            }
        }
    }
    Ok(create_bitmap(scope, Surface::new(size[0], size[1])))
}

fn exception_value<'s>(scope: &mut v8::PinScope<'s, '_>, error: Throw) -> v8::Local<'s, v8::Value> {
    match error {
        Throw::Type(message) => {
            let text = v8_str(scope, &message);
            v8::Exception::type_error(scope, text)
        }
        Throw::Range(message) => {
            let text = v8_str(scope, &message);
            v8::Exception::range_error(scope, text)
        }
        Throw::Syntax(message) => {
            let text = v8_str(scope, &message);
            v8::Exception::syntax_error(scope, text)
        }
        Throw::Dom(name, message) => crate::impls::dom_exception(scope, name, &message),
        Throw::Pending => v8::undefined(scope).into(),
    }
}

pub fn rejected<'s>(scope: &mut v8::PinScope<'s, '_>, error: Throw) -> v8::Local<'s, v8::Value> {
    let resolver = v8::PromiseResolver::new(scope).expect("resolver");
    let exception = exception_value(scope, error);
    resolver.reject(scope, exception);
    resolver.get_promise(scope).into()
}

pub fn resolved<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    value: v8::Local<'s, v8::Value>,
) -> v8::Local<'s, v8::Value> {
    let resolver = v8::PromiseResolver::new(scope).expect("resolver");
    resolver.resolve(scope, value);
    resolver.get_promise(scope).into()
}

h!(create_image_bitmap(scope, args, rv) {
  let promise = {
    v8::tc_scope!(let tc, scope);
    match bitmap_source(tc, args.get(0)) {
      Ok(bitmap) => {
        let value = bitmap.into();
        resolved(tc, value)
      }
      Err(Throw::Pending) => {
        let exception = tc.exception().unwrap_or_else(|| v8::undefined(tc).into());
        tc.reset();
        let resolver = v8::PromiseResolver::new(tc).expect("resolver");
        resolver.reject(tc, exception);
        resolver.get_promise(tc).into()
      }
      Err(error) => rejected(tc, error),
    }
  };
  rv.set(promise);
  Ok(())
});

h!(image_data_constructor(scope, args, rv) {
  let first = args.get(0);
  let from_data = is_plain_object(first);
  let width = to_uint32(number_of(scope, if from_data { args.get(1) } else { first })?) as f64;
  let height = if from_data {
    let given = args.get(2);
    if given.is_undefined() {
      let object = first.to_object(scope).ok_or(Throw::Pending)?;
      let length = get_prop(scope, object, "length").ok_or(Throw::Pending)?;
      let length = number_of(scope, length)?;
      length / 4.0 / if width == 0.0 { 1.0 } else { width }
    } else {
      to_uint32(number_of(scope, given)?) as f64
    }
  } else {
    to_uint32(number_of(scope, args.get(1))?) as f64
  };
  if width == 0.0 || height == 0.0 || height.is_nan() {
    return Err(Throw::Dom("IndexSizeError", "Failed to construct 'ImageData': The source width is zero or not a number.".into()));
  }
  let settings = args.get(if from_data { 3 } else { 2 });
  let color_space = dict_text(scope, settings, "colorSpace").unwrap_or_else(|| "srgb".into());
  let pixel_format = dict_text(scope, settings, "pixelFormat").unwrap_or_else(|| "rgba-unorm8".into());
  let data = if from_data {
    first
  } else {
    if width * height * 4.0 > 2147483647.0 {
      return Err(Throw::Range("Failed to construct 'ImageData': Out of memory at ImageData creation".into()));
    }
    clamped_array(scope, &vec![0u8; (width * height * 4.0) as usize])
  };
  let fields = ImageDataFields { width, height, data: v8::Global::new(scope, data), color_space, pixel_format };
  host::adopt_this(scope, args.this(), Backing::Data(Box::new(fields)));
  Ok(())
});

fn this_image_data<'s, R>(
    scope: &mut v8::PinScope<'s, '_>,
    args: &v8::FunctionCallbackArguments<'s>,
    f: impl FnOnce(&ImageDataFields) -> R,
) -> Result<R, Throw> {
    let id = host::this_obj(scope, args)?;
    host::data_ref::<ImageDataFields, _>(id, f)
        .ok_or_else(|| Throw::Type("Illegal invocation".into()))
}

h!(image_data_width(scope, args, rv) {
  let width = this_image_data(scope, args, |fields| fields.width)?;
  rv.set_double(width);
  Ok(())
});

h!(image_data_height(scope, args, rv) {
  let height = this_image_data(scope, args, |fields| fields.height)?;
  rv.set_double(height);
  Ok(())
});

h!(image_data_data(scope, args, rv) {
  let data = this_image_data(scope, args, |fields| fields.data.clone())?;
  rv.set(v8::Local::new(scope, &data));
  Ok(())
});

h!(image_data_color_space(scope, args, rv) {
  let text = this_image_data(scope, args, |fields| fields.color_space.clone())?;
  set_str(scope, rv, &text)
});

h!(image_data_pixel_format(scope, args, rv) {
  let text = this_image_data(scope, args, |fields| fields.pixel_format.clone())?;
  set_str(scope, rv, &text)
});

h!(path_constructor(scope, args, rv) {
  host::adopt_this(scope, args.this(), Backing::Data(Box::new(Path2dData)));
  Ok(())
});

h!(path_method(scope, args, rv) {
  let id = host::this_obj(scope, args)?;
  host::data_ref::<Path2dData, _>(id, |_| ()).ok_or_else(|| Throw::Type("Illegal invocation".into()))?;
  Ok(())
});

pub fn entries() -> Vec<Entry> {
    use Kind::*;
    let mut list: Vec<Entry> = Vec::new();
    for iface in [
        "CanvasRenderingContext2D",
        "OffscreenCanvasRenderingContext2D",
    ] {
        list.push((iface, "canvas", Get, context_canvas));
        for (property, _) in PROPERTIES {
            list.push((iface, *property, Get, context_get));
            list.push((iface, *property, Set, context_set));
        }
        for method in LOGGED_METHODS {
            list.push((iface, *method, Method, logged_method));
        }
        let methods: Vec<(&'static str, crate::bindings::Handler)> = vec![
            ("getContextAttributes", get_context_attributes),
            ("isContextLost", is_context_lost),
            ("save", save),
            ("restore", restore),
            ("reset", reset),
            ("scale", scale),
            ("rotate", rotate),
            ("translate", translate),
            ("transform", transform),
            ("setTransform", set_transform),
            ("resetTransform", reset_transform),
            ("getTransform", get_transform),
            ("createLinearGradient", create_linear_gradient),
            ("createRadialGradient", create_radial_gradient),
            ("createConicGradient", create_conic_gradient),
            ("createPattern", create_pattern),
            ("getLineDash", get_line_dash),
            ("isPointInPath", is_point_in),
            ("isPointInStroke", is_point_in),
            ("fillRect", fill_rect),
            ("clearRect", clear_rect),
            ("drawImage", draw_image),
            ("createImageData", create_image_data_method),
            ("getImageData", get_image_data),
            ("putImageData", put_image_data),
            ("measureText", measure_text),
        ];
        for (method, handler) in methods {
            list.push((iface, method, Method, handler));
        }
    }
    list.extend([
        (
            "CanvasGradient",
            "addColorStop",
            Method,
            add_color_stop as crate::bindings::Handler,
        ),
        (
            "CanvasPattern",
            "setTransform",
            Method,
            pattern_set_transform,
        ),
        ("HTMLCanvasElement", "width", Get, canvas_width),
        ("HTMLCanvasElement", "height", Get, canvas_height),
        ("HTMLCanvasElement", "width", Set, set_canvas_width),
        ("HTMLCanvasElement", "height", Set, set_canvas_height),
        (
            "HTMLCanvasElement",
            "getContext",
            Method,
            canvas_get_context,
        ),
        ("HTMLCanvasElement", "toDataURL", Method, to_data_url),
        ("HTMLCanvasElement", "toBlob", Method, to_blob),
        (
            "HTMLCanvasElement",
            "transferControlToOffscreen",
            Method,
            transfer_control_to_offscreen,
        ),
        (
            "OffscreenCanvas",
            "constructor",
            Construct,
            offscreen_constructor,
        ),
        ("OffscreenCanvas", "width", Get, offscreen_width),
        ("OffscreenCanvas", "height", Get, offscreen_height),
        ("OffscreenCanvas", "width", Set, set_offscreen_width),
        ("OffscreenCanvas", "height", Set, set_offscreen_height),
        (
            "OffscreenCanvas",
            "getContext",
            Method,
            offscreen_get_context,
        ),
        (
            "OffscreenCanvas",
            "transferToImageBitmap",
            Method,
            transfer_to_image_bitmap,
        ),
        ("OffscreenCanvas", "convertToBlob", Method, convert_to_blob),
        ("ImageBitmap", "width", Get, bitmap_width),
        ("ImageBitmap", "height", Get, bitmap_height),
        ("ImageBitmap", "close", Method, bitmap_close),
        ("Window", "createImageBitmap", Method, create_image_bitmap),
        (
            "ImageData",
            "constructor",
            Construct,
            image_data_constructor,
        ),
        ("ImageData", "width", Get, image_data_width),
        ("ImageData", "height", Get, image_data_height),
        ("ImageData", "data", Get, image_data_data),
        ("ImageData", "colorSpace", Get, image_data_color_space),
        ("ImageData", "pixelFormat", Get, image_data_pixel_format),
        ("Path2D", "constructor", Construct, path_constructor),
    ]);
    for method in [
        "addPath",
        "roundRect",
        "arc",
        "arcTo",
        "bezierCurveTo",
        "closePath",
        "ellipse",
        "lineTo",
        "moveTo",
        "quadraticCurveTo",
        "rect",
    ] {
        list.push(("Path2D", method, Method, path_method));
    }
    list
}
