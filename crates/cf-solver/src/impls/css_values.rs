use crate::dom::{NodeData, NodeId, Ns};
use crate::host::dom;
use crate::impls::css::{Declarations, RULES, RuleKind};
use std::cell::RefCell;
use std::collections::HashMap;

#[allow(dead_code)]
struct Recorded {
    properties: Vec<String>,
    values: Vec<(String, String)>,
    by_camel: HashMap<String, usize>,
}

fn recorded() -> &'static Recorded {
    crate::machine::memo(crate::machine::Slot::CssValues, || {
        let value: serde_json::Value =
            serde_json::from_value(crate::machine::file("computed-style-chrome-158.json"))
                .unwrap_or_default();
        let properties = value["properties"]
            .as_array()
            .map(|items| {
                items
                    .iter()
                    .filter_map(|item| item.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default();
        let values: Vec<(String, String)> = value["values"]
            .as_array()
            .map(|items| {
                items
                    .iter()
                    .filter_map(|item| {
                        Some((item[0].as_str()?.to_string(), item[1].as_str()?.to_string()))
                    })
                    .collect()
            })
            .unwrap_or_default();
        let by_camel = values
            .iter()
            .enumerate()
            .map(|(index, (name, _))| (name.clone(), index))
            .collect();
        Recorded {
            properties,
            values,
            by_camel,
        }
    })
}

const FONT_LONGHANDS: [&str; 7] = [
    "font-style",
    "font-variant",
    "font-weight",
    "font-stretch",
    "font-size",
    "line-height",
    "font-family",
];

fn font_longhands(value: &str) -> Option<Vec<(&'static str, String)>> {
    let mut style = "normal".to_string();
    let mut variant = "normal".to_string();
    let mut weight = "normal".to_string();
    let words: Vec<&str> = value.split_whitespace().collect();
    let mut index = 0;
    while index < words.len() {
        let word = words[index].to_ascii_lowercase();
        match word.as_str() {
            "italic" | "oblique" => style = word,
            "small-caps" => variant = word,
            "bold" | "bolder" | "lighter" | "100" | "200" | "300" | "400" | "500" | "600"
            | "700" | "800" | "900" => weight = if word == "bold" { "700".into() } else { word },
            "normal" => {}
            _ => break,
        }
        index += 1;
    }
    let size_part = words.get(index)?;
    let (size, line_height) = match size_part.split_once('/') {
        Some((size, line)) => (size.to_string(), line.to_string()),
        None => (size_part.to_string(), "normal".to_string()),
    };
    let family = words[index + 1..].join(" ");
    if family.is_empty() {
        return None;
    }
    Some(vec![
        ("font-style", style),
        ("font-variant", variant),
        ("font-weight", weight),
        ("font-stretch", "normal".into()),
        ("font-size", size),
        ("line-height", line_height),
        ("font-family", family),
    ])
}

pub fn expand(declarations: Declarations) -> Declarations {
    let mut items: Vec<(String, String, bool)> = Vec::new();
    for (name, value, important) in declarations.items {
        let value = normalize_value(&name, &value).unwrap_or(value);
        if name == "font"
            && let Some(longhands) = font_longhands(&value)
        {
            items.retain(|(existing, _, _)| {
                !FONT_LONGHANDS.contains(&existing.as_str()) && existing != "font"
            });
            items.push((name, value, important));
            for (longhand, longhand_value) in longhands {
                items.push((longhand.to_string(), longhand_value, important));
            }
            continue;
        }
        items.push((name, value, important));
    }
    Declarations { items }
}

pub fn longhands(_name: &str) -> Vec<&'static str> {
    Vec::new()
}

fn is_length_property(name: &str) -> bool {
    matches!(
        name,
        "left"
            | "top"
            | "right"
            | "bottom"
            | "width"
            | "height"
            | "min-width"
            | "min-height"
            | "max-width"
            | "max-height"
            | "font-size"
            | "letter-spacing"
            | "word-spacing"
            | "text-indent"
            | "gap"
            | "row-gap"
            | "column-gap"
            | "outline-width"
            | "outline-offset"
            | "inset"
            | "border-radius"
            | "border-width"
            | "margin"
            | "padding"
    ) || name.starts_with("margin-")
        || name.starts_with("padding-")
        || name.starts_with("inset-")
        || (name.starts_with("border-") && (name.ends_with("-width") || name.ends_with("-radius")))
}

fn leading_zero(value: &str) -> String {
    let chars: Vec<char> = value.chars().collect();
    let mut out = String::with_capacity(value.len() + 2);
    for (index, character) in chars.iter().enumerate() {
        let previous = if index > 0 {
            Some(chars[index - 1])
        } else {
            None
        };
        let next_is_digit = chars
            .get(index + 1)
            .map(|next| next.is_ascii_digit())
            .unwrap_or(false);
        if *character == '.'
            && next_is_digit
            && !previous
                .map(|previous| previous.is_ascii_alphanumeric())
                .unwrap_or(false)
        {
            out.push('0');
        }
        out.push(*character);
    }
    out
}

pub fn normalize_value(name: &str, value: &str) -> Option<String> {
    let collapsed = leading_zero(&value.split_whitespace().collect::<Vec<_>>().join(" "));
    if is_length_property(name) {
        let parts: Vec<String> = collapsed
            .split(' ')
            .map(|part| {
                if part == "0" {
                    "0px".to_string()
                } else {
                    part.to_string()
                }
            })
            .collect();
        return Some(parts.join(" "));
    }
    Some(collapsed)
}

pub fn property_value(declarations: &Declarations, name: &str) -> String {
    declarations
        .items
        .iter()
        .find(|(existing, _, _)| existing == name)
        .map(|(_, value, _)| value.clone())
        .unwrap_or_default()
}

pub fn serialize_block(declarations: &Declarations) -> String {
    let has_font = declarations.items.iter().any(|(name, _, _)| name == "font");
    declarations
        .items
        .iter()
        .filter(|(name, _, _)| !(has_font && FONT_LONGHANDS.contains(&name.as_str())))
        .map(|(name, value, important)| {
            format!(
                "{name}: {value}{};",
                if *important { " !important" } else { "" }
            )
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn default_display(local: &str, ns: Ns) -> &'static str {
    if ns != Ns::Html {
        return "inline";
    }
    match local {
        "head" | "script" | "style" | "title" | "meta" | "link" | "template" | "noscript"
        | "base" | "datalist" | "param" | "area" | "map" => "none",
        "html" | "body" | "div" | "p" | "form" | "section" | "article" | "aside" | "nav"
        | "header" | "footer" | "main" | "h1" | "h2" | "h3" | "h4" | "h5" | "h6" | "ul" | "ol"
        | "dl" | "dd" | "dt" | "pre" | "blockquote" | "figure" | "figcaption" | "hr"
        | "address" | "fieldset" | "legend" | "details" | "dialog" | "menu" | "center"
        | "hgroup" | "search" | "picture" => "block",
        "li" | "summary" => {
            if local == "li" {
                "list-item"
            } else {
                "block"
            }
        }
        "table" => "table",
        "tr" => "table-row",
        "td" | "th" => "table-cell",
        "thead" => "table-header-group",
        "tbody" => "table-row-group",
        "tfoot" => "table-footer-group",
        "caption" => "table-caption",
        "col" => "table-column",
        "colgroup" => "table-column-group",
        "input" | "button" | "select" | "textarea" | "meter" | "progress" => "inline-block",
        "ruby" => "ruby",
        "rt" => "ruby-text",
        _ => "inline",
    }
}

fn declared_values(node: NodeId) -> HashMap<String, String> {
    let mut values = HashMap::new();
    let doc = dom(|dom| dom.node(node).doc);
    let mut sheets = crate::impls::css::document_sheets(doc);
    let shadow_styles: Vec<NodeId> = dom(|dom| {
        let root = dom.root(node);
        if matches!(dom.node(root).data, NodeData::ShadowRoot { .. }) {
            dom.descendants(root)
                .into_iter()
                .filter(|id| dom.node(*id).is_html("style"))
                .collect()
        } else {
            Vec::new()
        }
    });
    sheets.extend(
        shadow_styles
            .into_iter()
            .filter_map(crate::impls::css::sheet_for),
    );
    for sheet in sheets {
        let rules = crate::impls::css::SHEETS.with(|sheets| sheets.borrow()[sheet].rules.clone());
        let mut stack = rules;
        let mut ordered = Vec::new();
        while !stack.is_empty() {
            let rule = stack.remove(0);
            let kind = RULES.with(|rules| rules.borrow()[rule].kind.clone());
            match kind {
                RuleKind::Style {
                    selector,
                    declarations,
                } => ordered.push((selector, declarations)),
                RuleKind::Media {
                    condition,
                    children,
                } if media_matches(&condition) => {
                    for (index, child) in children.into_iter().enumerate() {
                        stack.insert(index, child);
                    }
                }
                _ => {}
            }
        }
        for (selector, declarations) in ordered {
            let Some(list) = crate::selectors::parse(&selector) else {
                continue;
            };
            if dom(|dom| crate::selectors::matches(dom, &list, node, None)) {
                for (name, value, _) in declarations.items {
                    values.insert(name, value);
                }
            }
        }
    }
    if let Some(style) = dom(|dom| dom.attr(node, "style").map(str::to_string)) {
        for (name, value, _) in crate::impls::css::parse_declarations(&style).items {
            values.insert(name, value);
        }
    }
    values
}

type CacheKey = (NodeId, Option<String>);
type CacheEntry = (u64, Declarations);

thread_local! {
  static CACHE: RefCell<HashMap<CacheKey, CacheEntry>> = RefCell::new(HashMap::new());
}

pub fn computed(node: NodeId, pseudo: Option<&str>) -> Declarations {
    let version = dom(|dom| dom.version);
    let key = (node, pseudo.map(str::to_string));
    if let Some(cached) = CACHE.with(|cache| {
        cache
            .borrow()
            .get(&key)
            .filter(|(cached, _)| *cached == version)
            .map(|(_, declarations)| declarations.clone())
    }) {
        return cached;
    }
    let recorded = recorded();
    let (local, ns, is_body, connected) = dom(|dom| match &dom.node(node).data {
        NodeData::Element(element) => (
            element.local.clone(),
            element.ns,
            element.ns == Ns::Html && element.local == "body",
            dom.is_connected(node),
        ),
        _ => (String::new(), Ns::Html, false, false),
    });
    let declared = if connected {
        declared_values(node)
    } else {
        HashMap::new()
    };
    let mut items = Vec::with_capacity(recorded.values.len());
    for (name, initial) in &recorded.values {
        let dashed = crate::impls::css::camel_to_dashed(name);
        let value = if !connected {
            String::new()
        } else if let Some(value) = declared.get(&dashed) {
            value.clone()
        } else if name == "display" {
            default_display(&local, ns).to_string()
        } else if !is_body && name.starts_with("margin") && initial == "8px" {
            "0px".to_string()
        } else {
            initial.clone()
        };
        items.push((dashed, value, false));
    }
    let declarations = Declarations { items };
    CACHE.with(|cache| {
        cache
            .borrow_mut()
            .insert(key, (version, declarations.clone()))
    });
    declarations
}

pub fn computed_property_names() -> &'static [String] {
    &recorded().properties
}

const PREFERENCES: [(&str, &str); 19] = [
    ("prefers-color-scheme", "light"),
    ("forced-colors", "none"),
    ("prefers-contrast", "no-preference"),
    ("prefers-reduced-motion", "no-preference"),
    ("inverted-colors", "none"),
    ("prefers-reduced-data", "no-preference"),
    ("prefers-reduced-transparency", "no-preference"),
    ("hover", "hover"),
    ("any-hover", "hover"),
    ("pointer", "fine"),
    ("any-pointer", "fine"),
    ("display-mode", "browser"),
    ("color-gamut", "srgb"),
    ("dynamic-range", "standard"),
    ("video-dynamic-range", "standard"),
    ("scripting", "enabled"),
    ("update", "fast"),
    ("overflow-block", "scroll"),
    ("overflow-inline", "scroll"),
];

const RANGED: [(&str, &[&str]); 3] = [
    ("color-gamut", &["srgb", "p3", "rec2020"]),
    ("dynamic-range", &["standard", "high"]),
    ("video-dynamic-range", &["standard", "high"]),
];

fn preference(name: &str) -> Option<&'static str> {
    crate::machine::value("mediaFeatures")
        .and_then(|features| features.get(name))
        .and_then(|value| value.as_str())
        .or_else(|| {
            PREFERENCES
                .iter()
                .find(|(key, _)| *key == name)
                .map(|(_, value)| *value)
        })
}

fn length_in_pixels(text: &str) -> Option<f64> {
    let split = text
        .find(|c: char| c.is_ascii_alphabetic())
        .unwrap_or(text.len());
    let number: f64 = text[..split].parse().ok()?;
    let factor = match &text[split..] {
        "" | "px" => 1.0,
        "em" | "rem" => 16.0,
        "pt" => 96.0 / 72.0,
        "cm" => 96.0 / 2.54,
        "mm" => 96.0 / 25.4,
        "in" => 96.0,
        _ => return None,
    };
    Some(number * factor)
}

fn resolution_in_dppx(text: &str) -> Option<f64> {
    let split = text.find(|c: char| c.is_ascii_alphabetic())?;
    let number: f64 = text[..split].parse().ok()?;
    let factor = match &text[split..] {
        "dppx" | "x" => 1.0,
        "dpi" => 1.0 / 96.0,
        "dpcm" => 2.54 / 96.0,
        _ => return None,
    };
    Some(number * factor)
}

fn compare(actual: f64, wanted: Option<f64>, bound: &str) -> bool {
    let Some(wanted) = wanted.filter(|value| !value.is_nan()) else {
        return false;
    };
    match bound {
        "min" => actual >= wanted,
        "max" => actual <= wanted,
        _ => (actual - wanted).abs() < 1e-9,
    }
}

fn feature_matches(expression: &str) -> bool {
    let profile = crate::impls::navigator::profile();
    let width = crate::machine::window("innerWidth", 1366.0);
    let height = crate::machine::window("innerHeight", 757.0);
    let pixel_ratio = crate::machine::window("devicePixelRatio", 1.0);
    for (operator, bound) in [("<=", "max"), (">=", "min"), ("<", "below"), (">", "above")] {
        if let Some((left, right)) = expression.split_once(operator) {
            let actual = match left.trim() {
                "width" => width,
                "height" => height,
                _ => return false,
            };
            let Some(wanted) = length_in_pixels(right.trim()) else {
                return false;
            };
            return match bound {
                "max" => actual <= wanted,
                "min" => actual >= wanted,
                "below" => actual < wanted,
                _ => actual > wanted,
            };
        }
    }
    let (raw_name, value) = match expression.split_once(':') {
        Some((name, value)) => (name.trim(), Some(value.trim())),
        None => (expression.trim(), None),
    };
    let (bound, name) = if let Some(name) = raw_name.strip_prefix("min-") {
        ("min", name)
    } else if let Some(name) = raw_name.strip_prefix("max-") {
        ("max", name)
    } else {
        ("exact", raw_name)
    };
    if matches!(
        name,
        "resolution" | "-webkit-device-pixel-ratio" | "device-pixel-ratio"
    ) {
        let Some(value) = value else { return true };
        return compare(
            pixel_ratio,
            if name == "resolution" {
                resolution_in_dppx(value)
            } else {
                value.parse().ok()
            },
            bound,
        );
    }
    let numeric = match name {
        "width" => Some(width),
        "height" => Some(height),
        "device-width" => Some(profile.screen[0]),
        "device-height" => Some(profile.screen[1]),
        "color" => Some(profile.screen[4] / 3.0),
        "monochrome" | "color-index" => Some(0.0),
        _ => None,
    };
    if let Some(actual) = numeric {
        let Some(value) = value else {
            return actual != 0.0;
        };
        return compare(
            actual,
            if matches!(name, "color" | "monochrome" | "color-index") {
                value.parse().ok()
            } else {
                length_in_pixels(value)
            },
            bound,
        );
    }
    if name == "orientation" {
        return value.is_none_or(|value| {
            value
                == if width >= height {
                    "landscape"
                } else {
                    "portrait"
                }
        });
    }
    if matches!(name, "aspect-ratio" | "device-aspect-ratio") {
        let mut parts = value
            .unwrap_or("")
            .split('/')
            .map(|part| part.trim().parse::<f64>().unwrap_or(f64::NAN));
        let left = parts.next().unwrap_or(f64::NAN);
        let right = parts.next().unwrap_or(1.0);
        return compare(width / height, Some(left / right), bound);
    }
    if name == "grid" {
        return value == Some("0");
    }
    let Some(preference) = preference(name) else {
        return false;
    };
    let Some(value) = value else {
        return preference != "none" && preference != "no-preference";
    };
    if let Some((_, levels)) = RANGED.iter().find(|(key, _)| *key == name) {
        let rank = |level: &str| levels.iter().position(|candidate| *candidate == level);
        return matches!((rank(value), rank(preference)), (Some(wanted), Some(actual)) if wanted <= actual);
    }
    preference == value
}

fn condition_matches(condition: &str) -> bool {
    for (index, part) in condition.split(" and ").enumerate() {
        let token = part.trim();
        if let Some(inner) = token
            .strip_prefix('(')
            .and_then(|rest| rest.strip_suffix(')'))
        {
            if !feature_matches(inner) {
                return false;
            }
        } else if index == 0 {
            let kind = token.trim_start_matches("only ").trim();
            if kind != "all" && kind != "screen" {
                return false;
            }
        } else {
            return false;
        }
    }
    true
}

pub fn media_matches(query: &str) -> bool {
    let query = query.trim().to_ascii_lowercase();
    if query.is_empty() {
        return true;
    }
    query.split(',').any(|alternative| {
        let text = alternative.trim();
        if text.is_empty() {
            return false;
        }
        match text.strip_prefix("not ") {
            Some(rest) => !condition_matches(rest),
            None => condition_matches(text),
        }
    })
}

pub fn supports(_property: &str, _value: &str) -> bool {
    true
}

pub fn supports_condition(_condition: &str) -> bool {
    true
}
