use super::util::*;
use crate::bindings::{Kind, Throw, v8_str};
use crate::dom::{NodeData, NodeId, ObjId};
use crate::h;
use crate::host::{self, Backing, dom, with};
use crate::impls::Entry;
use std::cell::RefCell;
use std::collections::HashMap;

#[derive(Clone, Debug, Default)]
pub struct Declarations {
    pub items: Vec<(String, String, bool)>,
}

#[derive(Clone)]
pub enum DeclOwner {
    Inline(NodeId),
    Rule(usize),
    Computed(NodeId, Option<String>),
}

pub struct StyleDecl {
    pub owner: DeclOwner,
}

#[derive(Clone, Debug)]
pub enum RuleKind {
    Style {
        selector: String,
        declarations: Declarations,
    },
    Media {
        condition: String,
        children: Vec<usize>,
    },
    Supports {
        condition: String,
        children: Vec<usize>,
    },
    Keyframes {
        name: String,
        children: Vec<usize>,
    },
    Keyframe {
        key: String,
        declarations: Declarations,
    },
    FontFace {
        declarations: Declarations,
    },
    Import {
        href: String,
    },
    Other {
        text: String,
    },
}

#[derive(Clone, Debug)]
pub struct Rule {
    pub kind: RuleKind,
    pub parent_rule: Option<usize>,
    pub sheet: usize,
}

#[allow(dead_code)]
pub struct Sheet {
    pub owner: NodeId,
    pub rules: Vec<usize>,
    pub source: String,
}

thread_local! {
  pub static RULES: RefCell<Vec<Rule>> = const { RefCell::new(Vec::new()) };
  pub static SHEETS: RefCell<Vec<Sheet>> = const { RefCell::new(Vec::new()) };
  static SHEET_OF: RefCell<HashMap<NodeId, (String, usize)>> = RefCell::new(HashMap::new());
  static OBJECTS: RefCell<HashMap<(u8, usize), ObjId>> = RefCell::new(HashMap::new());
}

pub struct RuleList {
    pub sheet: Option<usize>,
    pub parent: Option<usize>,
}

pub struct SheetList(pub NodeId);
pub struct SheetRef(pub usize);
pub struct RuleRef(pub usize);

pub fn split_top_level(text: &str, separator: char) -> Vec<String> {
    let mut parts = Vec::new();
    let mut depth = 0i32;
    let mut quote: Option<char> = None;
    let mut current = String::new();
    let mut chars = text.chars().peekable();
    while let Some(character) = chars.next() {
        if let Some(open) = quote {
            current.push(character);
            if character == '\\' {
                if let Some(next) = chars.next() {
                    current.push(next);
                }
            } else if character == open {
                quote = None;
            }
            continue;
        }
        match character {
            '"' | '\'' => {
                quote = Some(character);
                current.push(character);
            }
            '(' | '[' => {
                depth += 1;
                current.push(character);
            }
            ')' | ']' => {
                depth -= 1;
                current.push(character);
            }
            _ if character == separator && depth == 0 => parts.push(std::mem::take(&mut current)),
            _ => current.push(character),
        }
    }
    parts.push(current);
    parts
}

pub fn parse_declarations(block: &str) -> Declarations {
    let mut items = Vec::new();
    for part in split_top_level(block, ';') {
        let Some(colon) = part.find(':') else {
            continue;
        };
        let name = part[..colon].trim().to_ascii_lowercase();
        let mut value = part[colon + 1..].trim().to_string();
        let mut important = false;
        if let Some(index) = value.to_ascii_lowercase().rfind("!important") {
            important = true;
            value = value[..index].trim().to_string();
        }
        if name.is_empty() {
            continue;
        }
        items.retain(|(existing, _, _): &(String, String, bool)| *existing != name);
        items.push((name, value, important));
    }
    crate::impls::css_values::expand(Declarations { items })
}

fn strip_comments(source: &str) -> String {
    let mut out = String::with_capacity(source.len());
    let mut rest = source;
    while let Some(start) = rest.find("/*") {
        out.push_str(&rest[..start]);
        match rest[start + 2..].find("*/") {
            Some(end) => rest = &rest[start + 2 + end + 2..],
            None => {
                rest = "";
                break;
            }
        }
    }
    out.push_str(rest);
    out
}

fn find_block(text: &[char], from: usize) -> (Option<usize>, Option<usize>) {
    let mut quote: Option<char> = None;
    let mut index = from;
    while index < text.len() {
        let character = text[index];
        if let Some(open) = quote {
            if character == '\\' {
                index += 1;
            } else if character == open {
                quote = None;
            }
        } else if character == '"' || character == '\'' {
            quote = Some(character);
        } else if character == '{' {
            return (Some(index), None);
        } else if character == ';' {
            return (None, Some(index));
        }
        index += 1;
    }
    (None, None)
}

fn matching_close(text: &[char], open: usize) -> usize {
    let mut depth = 0;
    let mut quote: Option<char> = None;
    let mut index = open;
    while index < text.len() {
        let character = text[index];
        if let Some(open) = quote {
            if character == '\\' {
                index += 1;
            } else if character == open {
                quote = None;
            }
        } else if character == '"' || character == '\'' {
            quote = Some(character);
        } else if character == '{' {
            depth += 1;
        } else if character == '}' {
            depth -= 1;
            if depth == 0 {
                return index;
            }
        }
        index += 1;
    }
    text.len()
}

fn parse_rules(
    text: &[char],
    from: usize,
    to: usize,
    sheet: usize,
    parent: Option<usize>,
    keyframes: bool,
) -> Vec<usize> {
    let mut out = Vec::new();
    let mut cursor = from;
    while cursor < to {
        let (open, semicolon) = find_block(text, cursor);
        match (open, semicolon) {
            (Some(open), _) if open < to => {
                let close = matching_close(text, open).min(to);
                let prelude: String = text[cursor..open]
                    .iter()
                    .collect::<String>()
                    .trim()
                    .to_string();
                let body_start = open + 1;
                let body: String = text[body_start..close].iter().collect();
                let index = RULES.with(|rules| {
                    let mut rules = rules.borrow_mut();
                    rules.push(Rule {
                        kind: RuleKind::Other {
                            text: String::new(),
                        },
                        parent_rule: parent,
                        sheet,
                    });
                    rules.len() - 1
                });
                let lower = prelude.to_ascii_lowercase();
                let kind = if keyframes {
                    RuleKind::Keyframe {
                        key: normalize_keyframe_key(&prelude),
                        declarations: parse_declarations(&body),
                    }
                } else if let Some(condition) = lower.strip_prefix("@media") {
                    let _ = condition;
                    let children = parse_rules(text, body_start, close, sheet, Some(index), false);
                    RuleKind::Media {
                        condition: normalize_media(prelude[6..].trim()),
                        children,
                    }
                } else if lower.starts_with("@supports") {
                    let children = parse_rules(text, body_start, close, sheet, Some(index), false);
                    RuleKind::Supports {
                        condition: prelude[9..].trim().to_string(),
                        children,
                    }
                } else if lower.starts_with("@keyframes") || lower.starts_with("@-webkit-keyframes")
                {
                    let name = prelude.split_whitespace().nth(1).unwrap_or("").to_string();
                    let children = parse_rules(text, body_start, close, sheet, Some(index), true);
                    RuleKind::Keyframes { name, children }
                } else if lower.starts_with("@font-face") {
                    RuleKind::FontFace {
                        declarations: parse_declarations(&body),
                    }
                } else if lower.starts_with('@') {
                    RuleKind::Other {
                        text: format!("{prelude} {{ {} }}", body.trim()),
                    }
                } else {
                    let selector = crate::selectors::parse(&prelude)
                        .map(|list| crate::selectors::serialize(&list));
                    match selector {
                        Some(selector) => RuleKind::Style {
                            selector,
                            declarations: parse_declarations(&body),
                        },
                        None => {
                            RULES.with(|rules| rules.borrow_mut().pop());
                            cursor = close + 1;
                            continue;
                        }
                    }
                };
                RULES.with(|rules| rules.borrow_mut()[index].kind = kind);
                out.push(index);
                cursor = close + 1;
            }
            (_, Some(semicolon)) if semicolon < to => {
                let statement: String = text[cursor..semicolon]
                    .iter()
                    .collect::<String>()
                    .trim()
                    .to_string();
                if statement.to_ascii_lowercase().starts_with("@import") {
                    let index = RULES.with(|rules| {
                        let mut rules = rules.borrow_mut();
                        rules.push(Rule {
                            kind: RuleKind::Import {
                                href: statement[7..].trim().to_string(),
                            },
                            parent_rule: parent,
                            sheet,
                        });
                        rules.len() - 1
                    });
                    out.push(index);
                }
                cursor = semicolon + 1;
            }
            _ => break,
        }
    }
    out
}

fn normalize_keyframe_key(prelude: &str) -> String {
    prelude
        .split(',')
        .map(|part| match part.trim().to_ascii_lowercase().as_str() {
            "from" => "0%".to_string(),
            "to" => "100%".to_string(),
            other => other.to_string(),
        })
        .collect::<Vec<_>>()
        .join(", ")
}

pub fn normalize_media(query: &str) -> String {
    let mut text = query.split_whitespace().collect::<Vec<_>>().join(" ");
    text = text.replace("( ", "(").replace(" )", ")");
    text
}

pub fn media_matches(query: &str) -> bool {
    crate::impls::css_values::media_matches(query)
}

pub fn sheet_for(owner: NodeId) -> Option<usize> {
    let (local, text) = dom(|dom| (dom.local_name(owner).to_string(), dom.child_text(owner)));
    if local != "style" {
        return None;
    }
    if let Some((source, index)) = SHEET_OF.with(|map| map.borrow().get(&owner).cloned())
        && source == text
    {
        return Some(index);
    }
    let index = SHEETS.with(|sheets| {
        let mut sheets = sheets.borrow_mut();
        sheets.push(Sheet {
            owner,
            rules: Vec::new(),
            source: text.clone(),
        });
        sheets.len() - 1
    });
    let chars: Vec<char> = strip_comments(&text).chars().collect();
    let rules = parse_rules(&chars, 0, chars.len(), index, None, false);
    SHEETS.with(|sheets| sheets.borrow_mut()[index].rules = rules);
    SHEET_OF.with(|map| map.borrow_mut().insert(owner, (text, index)));
    Some(index)
}

pub fn document_sheets(doc: NodeId) -> Vec<usize> {
    let owners: Vec<NodeId> = dom(|dom| {
        dom.descendants(doc)
            .into_iter()
            .filter(|id| dom.node(*id).is_html("style"))
            .collect()
    });
    owners.into_iter().filter_map(sheet_for).collect()
}

fn object_for<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    tag: u8,
    index: usize,
    iface: &str,
    make: impl FnOnce() -> Backing,
) -> v8::Local<'s, v8::Object> {
    if let Some(id) = OBJECTS.with(|objects| objects.borrow().get(&(tag, index)).copied())
        && let Some(wrapper) = host::wrapper(scope, id)
    {
        return wrapper;
    }
    let realm = host::realm_of_context(scope);
    let id = host::add_object(make(), realm);
    OBJECTS.with(|objects| objects.borrow_mut().insert((tag, index), id));
    host::create_wrapper(scope, id, iface)
}

pub fn style_sheet_list<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    doc: NodeId,
) -> v8::Local<'s, v8::Object> {
    object_for(scope, 0, doc as usize, "StyleSheetList", || {
        Backing::Data(Box::new(SheetList(doc)))
    })
}

fn sheet_object<'s>(scope: &mut v8::PinScope<'s, '_>, sheet: usize) -> v8::Local<'s, v8::Object> {
    object_for(scope, 1, sheet, "CSSStyleSheet", || {
        Backing::Data(Box::new(SheetRef(sheet)))
    })
}

fn rule_object<'s>(scope: &mut v8::PinScope<'s, '_>, rule: usize) -> v8::Local<'s, v8::Object> {
    let iface = RULES.with(|rules| match &rules.borrow()[rule].kind {
        RuleKind::Style { .. } => "CSSStyleRule",
        RuleKind::Media { .. } => "CSSMediaRule",
        RuleKind::Supports { .. } => "CSSSupportsRule",
        RuleKind::Keyframes { .. } => "CSSKeyframesRule",
        RuleKind::Keyframe { .. } => "CSSKeyframeRule",
        RuleKind::FontFace { .. } => "CSSFontFaceRule",
        RuleKind::Import { .. } => "CSSImportRule",
        RuleKind::Other { .. } => "CSSRule",
    });
    object_for(scope, 2, rule, iface, || {
        Backing::Data(Box::new(RuleRef(rule)))
    })
}

fn rule_list_object<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    sheet: Option<usize>,
    parent: Option<usize>,
) -> v8::Local<'s, v8::Object> {
    let key = match (sheet, parent) {
        (Some(sheet), _) => sheet * 2,
        (None, Some(parent)) => parent * 2 + 1,
        _ => usize::MAX,
    };
    object_for(scope, 3, key, "CSSRuleList", || {
        Backing::Data(Box::new(RuleList { sheet, parent }))
    })
}

fn rule_children(list: &RuleList) -> Vec<usize> {
    match (list.sheet, list.parent) {
        (Some(sheet), _) => SHEETS.with(|sheets| sheets.borrow()[sheet].rules.clone()),
        (None, Some(parent)) => RULES.with(|rules| match &rules.borrow()[parent].kind {
            RuleKind::Media { children, .. }
            | RuleKind::Supports { children, .. }
            | RuleKind::Keyframes { children, .. } => children.clone(),
            _ => Vec::new(),
        }),
        _ => Vec::new(),
    }
}

pub fn indexed<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    id: ObjId,
    index: u32,
) -> Option<Option<v8::Local<'s, v8::Value>>> {
    if let Some(doc) = host::data_ref::<SheetList, _>(id, |list| list.0) {
        let sheets = document_sheets(doc);
        return Some(
            sheets
                .get(index as usize)
                .map(|sheet| sheet_object(scope, *sheet).into()),
        );
    }
    if let Some(children) = host::data_ref::<RuleList, _>(id, rule_children) {
        return Some(
            children
                .get(index as usize)
                .map(|rule| rule_object(scope, *rule).into()),
        );
    }
    if is_computed(id) {
        return Some(
            crate::impls::css_values::computed_property_names()
                .get(index as usize)
                .map(|name| v8_str(scope, name).into()),
        );
    }
    if let Some(owner) = decl_of(id) {
        return Some(
            owner
                .items
                .get(index as usize)
                .map(|(name, _, _)| v8_str(scope, name).into()),
        );
    }
    None
}

pub fn length(id: ObjId) -> Option<u32> {
    if let Some(doc) = host::data_ref::<SheetList, _>(id, |list| list.0) {
        return Some(document_sheets(doc).len() as u32);
    }
    if let Some(children) = host::data_ref::<RuleList, _>(id, rule_children) {
        return Some(children.len() as u32);
    }
    if is_computed(id) {
        return Some(crate::impls::css_values::computed_property_names().len() as u32);
    }
    if let Some(items) = decl_of(id) {
        return Some(items.items.len() as u32);
    }
    None
}

fn is_computed(id: ObjId) -> bool {
    host::data_ref::<StyleDecl, _>(id, |decl| matches!(decl.owner, DeclOwner::Computed(..)))
        .unwrap_or(false)
}

fn decl_of(id: ObjId) -> Option<Declarations> {
    let owner = host::data_ref::<StyleDecl, _>(id, |decl| decl.owner.clone())?;
    Some(decl_items(&owner))
}

fn decl_items(owner: &DeclOwner) -> Declarations {
    match owner {
        DeclOwner::Inline(node) => dom(|dom| {
            dom.attr(*node, "style")
                .map(parse_declarations)
                .unwrap_or_default()
        }),
        DeclOwner::Rule(rule) => RULES.with(|rules| match &rules.borrow()[*rule].kind {
            RuleKind::Style { declarations, .. }
            | RuleKind::Keyframe { declarations, .. }
            | RuleKind::FontFace { declarations } => declarations.clone(),
            _ => Declarations::default(),
        }),
        DeclOwner::Computed(node, pseudo) => {
            crate::impls::css_values::computed(*node, pseudo.as_deref())
        }
    }
}

pub fn serialize_declarations(declarations: &Declarations) -> String {
    crate::impls::css_values::serialize_block(declarations)
}

fn write_inline<'s>(scope: &mut v8::PinScope<'s, '_>, node: NodeId, declarations: &Declarations) {
    let text = serialize_declarations(declarations);
    crate::impls::node::set_attribute_now(scope, node, "style", &text);
}

fn this_decl<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    args: &v8::FunctionCallbackArguments<'s>,
) -> Result<(ObjId, Declarations), Throw> {
    let id = host::this_obj(scope, args)?;
    let items = decl_of(id).ok_or(Throw::Type("Illegal invocation".into()))?;
    Ok((id, items))
}

fn update_decl<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    id: ObjId,
    update: impl FnOnce(&mut Declarations),
) -> Result<(), Throw> {
    let owner = host::data_ref::<StyleDecl, _>(id, |decl| match decl.owner {
        DeclOwner::Inline(node) => Some((true, node as usize)),
        DeclOwner::Rule(rule) => Some((false, rule)),
        DeclOwner::Computed(..) => None,
    });
    let Some(Some((inline, index))) = owner else {
        return Err(Throw::Dom("NoModificationAllowedError", "Failed to execute 'setProperty' on 'CSSStyleDeclaration': These styles are computed, and therefore read-only.".into()));
    };
    if inline {
        let node = index as NodeId;
        let mut declarations = decl_items(&DeclOwner::Inline(node));
        update(&mut declarations);
        write_inline(scope, node, &declarations);
    } else {
        RULES.with(|rules| {
            if let RuleKind::Style { declarations, .. } | RuleKind::Keyframe { declarations, .. } =
                &mut rules.borrow_mut()[index].kind
            {
                update(declarations);
            }
        });
    }
    Ok(())
}

pub fn set_property_value(
    declarations: &mut Declarations,
    name: &str,
    value: &str,
    important: bool,
) {
    let name = name.trim().to_ascii_lowercase();
    if value.trim().is_empty() {
        let longhands = crate::impls::css_values::longhands(&name);
        declarations.items.retain(|(existing, _, _)| {
            *existing != name && !longhands.contains(&existing.as_str())
        });
        return;
    }
    if value.to_ascii_lowercase().contains("!important") {
        return;
    }
    let Some(value) = crate::impls::css_values::normalize_value(&name, value.trim()) else {
        return;
    };
    let expanded = crate::impls::css_values::expand(Declarations {
        items: vec![(name.clone(), value, important)],
    });
    for (key, value, important) in expanded.items {
        match declarations
            .items
            .iter_mut()
            .find(|(existing, _, _)| *existing == key)
        {
            Some(entry) => {
                entry.1 = value;
                entry.2 = important;
            }
            None => declarations.items.push((key, value, important)),
        }
    }
}

h!(get_property_value(scope, args, rv) {
  let (_, declarations) = this_decl(scope, args)?;
  let name = arg_string(scope, args, 0)?.trim().to_ascii_lowercase();
  let value = crate::impls::css_values::property_value(&declarations, &name);
  set_str(scope, rv, &value)
});

h!(get_property_priority(scope, args, rv) {
  let (_, declarations) = this_decl(scope, args)?;
  let name = arg_string(scope, args, 0)?.to_ascii_lowercase();
  let important = declarations.items.iter().any(|(existing, _, important)| *existing == name && *important);
  set_str(scope, rv, if important { "important" } else { "" })
});

h!(set_property(scope, args, rv) {
  let id = host::this_obj(scope, args)?;
  let name = arg_string(scope, args, 0)?;
  let value = if args.get(1).is_null() { String::new() } else { arg_string(scope, args, 1)? };
  let important = args.length() > 2 && arg_string(scope, args, 2)?.eq_ignore_ascii_case("important");
  update_decl(scope, id, |declarations| set_property_value(declarations, &name, &value, important))
});

h!(remove_property(scope, args, rv) {
  let id = host::this_obj(scope, args)?;
  let name = arg_string(scope, args, 0)?.to_ascii_lowercase();
  let (_, declarations) = this_decl(scope, args)?;
  let old = crate::impls::css_values::property_value(&declarations, &name);
  update_decl(scope, id, |declarations| set_property_value(declarations, &name, "", false))?;
  set_str(scope, rv, &old)
});

h!(css_text(scope, args, rv) {
  let (_, declarations) = this_decl(scope, args)?;
  set_str(scope, rv, &serialize_declarations(&declarations))
});

h!(set_css_text(scope, args, rv) {
  let id = host::this_obj(scope, args)?;
  let text = arg_string(scope, args, 0)?;
  update_decl(scope, id, |declarations| *declarations = parse_declarations(&text))
});

h!(decl_length(scope, args, rv) {
  let id = host::this_obj(scope, args)?;
  rv.set_uint32(length(id).unwrap_or(0));
  Ok(())
});

h!(decl_item(scope, args, rv) {
  let (id, declarations) = this_decl(scope, args)?;
  let index = arg_u32(scope, args, 0)?;
  if is_computed(id) {
    let name = crate::impls::css_values::computed_property_names().get(index as usize).cloned().unwrap_or_default();
    return set_str(scope, rv, &name);
  }
  let name = declarations.items.get(index as usize).map(|(name, _, _)| name.clone()).unwrap_or_default();
  set_str(scope, rv, &name)
});

h!(decl_parent_rule(scope, args, rv) {
  let id = host::this_obj(scope, args)?;
  let rule = host::data_ref::<StyleDecl, _>(id, |decl| match decl.owner {
    DeclOwner::Rule(rule) => Some(rule),
    _ => None,
  })
  .flatten();
  match rule {
    Some(rule) => rv.set(rule_object(scope, rule).into()),
    None => rv.set_null(),
  }
  Ok(())
});

pub fn camel_to_dashed(name: &str) -> String {
    if name == "cssFloat" {
        return "float".into();
    }
    let mut out = String::new();
    for character in name.chars() {
        if character.is_ascii_uppercase() {
            out.push('-');
            out.push(character.to_ascii_lowercase());
        } else {
            out.push(character);
        }
    }
    if out.starts_with("webkit-") {
        out.insert(0, '-');
    }
    out
}

h!(named_style_get(scope, args, rv) {
  let (_, declarations) = this_decl(scope, args)?;
  let name = camel_to_dashed(&member_name(args));
  let value = crate::impls::css_values::property_value(&declarations, &name);
  set_str(scope, rv, &value)
});

h!(named_style_set(scope, args, rv) {
  let id = host::this_obj(scope, args)?;
  let name = camel_to_dashed(&member_name(args));
  let value = if args.get(0).is_null() { String::new() } else { arg_string(scope, args, 0)? };
  update_decl(scope, id, |declarations| set_property_value(declarations, &name, &value, false))
});

pub fn style_object<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    node: NodeId,
) -> v8::Local<'s, v8::Object> {
    let existing = dom(|dom| dom.node(node).element().and_then(|element| element.style));
    if let Some(id) = existing
        && let Some(wrapper) = host::wrapper(scope, id)
    {
        return wrapper;
    }
    let owner = host::node_obj(node);
    let realm = with(|host| host.objects[owner as usize].realm);
    let id = host::add_object(
        Backing::Data(Box::new(StyleDecl {
            owner: DeclOwner::Inline(node),
        })),
        realm,
    );
    host::dom_mut(|dom| {
        if let Some(element) = dom.node_mut(node).element_mut() {
            element.style = Some(id);
        }
    });
    host::create_wrapper(scope, id, "CSSStyleDeclaration")
}

pub fn computed_style<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    node: NodeId,
    pseudo: Option<String>,
) -> v8::Local<'s, v8::Object> {
    let realm = host::realm_of_context(scope);
    host::wrap_new(
        scope,
        Backing::Data(Box::new(StyleDecl {
            owner: DeclOwner::Computed(node, pseudo),
        })),
        realm,
        "CSSStyleDeclaration",
    )
}

h!(element_style(scope, args, rv) {
  let node = host::this_node(scope, args)?;
  rv.set(style_object(scope, node).into());
  Ok(())
});

h!(element_set_style(scope, args, rv) {
  let node = host::this_node(scope, args)?;
  let text = arg_string(scope, args, 0)?;
  let declarations = parse_declarations(&text);
  write_inline(scope, node, &declarations);
  Ok(())
});

fn this_sheet<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    args: &v8::FunctionCallbackArguments<'s>,
) -> Result<usize, Throw> {
    let id = host::this_obj(scope, args)?;
    host::data_ref::<SheetRef, _>(id, |sheet| sheet.0)
        .ok_or(Throw::Type("Illegal invocation".into()))
}

fn this_rule<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    args: &v8::FunctionCallbackArguments<'s>,
) -> Result<usize, Throw> {
    let id = host::this_obj(scope, args)?;
    host::data_ref::<RuleRef, _>(id, |rule| rule.0).ok_or(Throw::Type("Illegal invocation".into()))
}

h!(sheet_css_rules(scope, args, rv) {
  let sheet = this_sheet(scope, args)?;
  rv.set(rule_list_object(scope, Some(sheet), None).into());
  Ok(())
});

h!(sheet_owner_node(scope, args, rv) {
  let sheet = this_sheet(scope, args)?;
  let owner = SHEETS.with(|sheets| sheets.borrow()[sheet].owner);
  set_node(scope, rv, Some(owner))
});

h!(sheet_type(scope, args, rv) {
  set_str(scope, rv, "text/css")
});

h!(sheet_null(scope, args, rv) {
  rv.set_null();
  Ok(())
});

h!(sheet_disabled(scope, args, rv) {
  rv.set_bool(false);
  Ok(())
});

h!(sheet_media(scope, args, rv) {
  let sheet = this_sheet(scope, args)?;
  let object = object_for(scope, 4, sheet, "MediaList", || Backing::Plain);
  rv.set(object.into());
  Ok(())
});

h!(sheet_insert_rule(scope, args, rv) {
  let sheet = this_sheet(scope, args)?;
  let text = arg_string(scope, args, 0)?;
  let index = if args.length() > 1 { arg_u32(scope, args, 1)? as usize } else { 0 };
  let chars: Vec<char> = strip_comments(&text).chars().collect();
  let parsed = parse_rules(&chars, 0, chars.len(), sheet, None, false);
  let Some(rule) = parsed.first().copied() else {
    return Err(Throw::Dom("SyntaxError", format!("Failed to execute 'insertRule' on 'CSSStyleSheet': Failed to parse the rule '{text}'.")));
  };
  let length = SHEETS.with(|sheets| sheets.borrow()[sheet].rules.len());
  if index > length {
    return Err(Throw::Dom("IndexSizeError", format!("Failed to execute 'insertRule' on 'CSSStyleSheet': The index provided ({index}) is larger than the maximum index ({length}).")));
  }
  SHEETS.with(|sheets| sheets.borrow_mut()[sheet].rules.insert(index, rule));
  rv.set_uint32(index as u32);
  Ok(())
});

h!(sheet_delete_rule(scope, args, rv) {
  let sheet = this_sheet(scope, args)?;
  let index = arg_u32(scope, args, 0)? as usize;
  SHEETS.with(|sheets| {
    let mut sheets = sheets.borrow_mut();
    if index < sheets[sheet].rules.len() {
      sheets[sheet].rules.remove(index);
    }
  });
  Ok(())
});

h!(rule_type(scope, args, rv) {
  let rule = this_rule(scope, args)?;
  let kind = RULES.with(|rules| match &rules.borrow()[rule].kind {
    RuleKind::Style { .. } => 1,
    RuleKind::Import { .. } => 3,
    RuleKind::Media { .. } => 4,
    RuleKind::FontFace { .. } => 5,
    RuleKind::Keyframes { .. } => 7,
    RuleKind::Keyframe { .. } => 8,
    RuleKind::Supports { .. } => 12,
    RuleKind::Other { .. } => 0,
  });
  rv.set_int32(kind);
  Ok(())
});

h!(rule_parent_rule(scope, args, rv) {
  let rule = this_rule(scope, args)?;
  let parent = RULES.with(|rules| rules.borrow()[rule].parent_rule);
  match parent {
    Some(parent) => rv.set(rule_object(scope, parent).into()),
    None => rv.set_null(),
  }
  Ok(())
});

h!(rule_parent_sheet(scope, args, rv) {
  let rule = this_rule(scope, args)?;
  let sheet = RULES.with(|rules| rules.borrow()[rule].sheet);
  rv.set(sheet_object(scope, sheet).into());
  Ok(())
});

pub fn rule_text(rule: usize) -> String {
    let kind = RULES.with(|rules| rules.borrow()[rule].kind.clone());
    match kind {
        RuleKind::Style {
            selector,
            declarations,
        } => {
            let block = serialize_declarations(&declarations);
            if block.is_empty() {
                format!("{selector} {{ }}")
            } else {
                format!("{selector} {{ {block} }}")
            }
        }
        RuleKind::Keyframe { key, declarations } => {
            format!("{key} {{ {} }}", serialize_declarations(&declarations))
        }
        RuleKind::Media {
            condition,
            children,
        } => format!(
            "@media {condition} {{\n{}\n}}",
            children
                .iter()
                .map(|child| format!("  {}", rule_text(*child)))
                .collect::<Vec<_>>()
                .join("\n")
        ),
        RuleKind::Supports {
            condition,
            children,
        } => format!(
            "@supports {condition} {{\n{}\n}}",
            children
                .iter()
                .map(|child| format!("  {}", rule_text(*child)))
                .collect::<Vec<_>>()
                .join("\n")
        ),
        RuleKind::Keyframes { name, children } => format!(
            "@keyframes {name} {{ \n{}\n}}",
            children
                .iter()
                .map(|child| format!("  {}", rule_text(*child)))
                .collect::<Vec<_>>()
                .join("\n")
        ),
        RuleKind::FontFace { declarations } => {
            format!("@font-face {{ {} }}", serialize_declarations(&declarations))
        }
        RuleKind::Import { href } => format!("@import {href};"),
        RuleKind::Other { text } => text,
    }
}

h!(rule_css_text(scope, args, rv) {
  let rule = this_rule(scope, args)?;
  set_str(scope, rv, &rule_text(rule))
});

h!(rule_selector_text(scope, args, rv) {
  let rule = this_rule(scope, args)?;
  let selector = RULES.with(|rules| match &rules.borrow()[rule].kind {
    RuleKind::Style { selector, .. } => selector.clone(),
    _ => String::new(),
  });
  set_str(scope, rv, &selector)
});

h!(rule_style(scope, args, rv) {
  let rule = this_rule(scope, args)?;
  let object = object_for(scope, 5, rule, "CSSStyleDeclaration", || Backing::Data(Box::new(StyleDecl { owner: DeclOwner::Rule(rule) })));
  rv.set(object.into());
  Ok(())
});

h!(rule_css_rules(scope, args, rv) {
  let rule = this_rule(scope, args)?;
  rv.set(rule_list_object(scope, None, Some(rule)).into());
  Ok(())
});

h!(rule_condition_text(scope, args, rv) {
  let rule = this_rule(scope, args)?;
  let condition = RULES.with(|rules| match &rules.borrow()[rule].kind {
    RuleKind::Media { condition, .. } | RuleKind::Supports { condition, .. } => condition.clone(),
    _ => String::new(),
  });
  set_str(scope, rv, &condition)
});

h!(rule_media(scope, args, rv) {
  let rule = this_rule(scope, args)?;
  let object = object_for(scope, 6, rule, "MediaList", || Backing::Plain);
  rv.set(object.into());
  Ok(())
});

h!(keyframes_name(scope, args, rv) {
  let rule = this_rule(scope, args)?;
  let name = RULES.with(|rules| match &rules.borrow()[rule].kind {
    RuleKind::Keyframes { name, .. } => name.clone(),
    _ => String::new(),
  });
  set_str(scope, rv, &name)
});

h!(keyframe_key(scope, args, rv) {
  let rule = this_rule(scope, args)?;
  let key = RULES.with(|rules| match &rules.borrow()[rule].kind {
    RuleKind::Keyframe { key, .. } => key.clone(),
    _ => String::new(),
  });
  set_str(scope, rv, &key)
});

h!(style_element_sheet(scope, args, rv) {
  let node = host::this_node(scope, args)?;
  let connected = dom(|dom| dom.is_connected(node) && matches!(dom.node(dom.root(node)).data, NodeData::Document(_)));
  if !connected {
    rv.set_null();
    return Ok(());
  }
  match sheet_for(node) {
    Some(sheet) => rv.set(sheet_object(scope, sheet).into()),
    None => rv.set_null(),
  }
  Ok(())
});

h!(css_supports(scope, args, rv) {
  let first = arg_string(scope, args, 0)?;
  let result = if args.length() > 1 {
    let value = arg_string(scope, args, 1)?;
    crate::impls::css_values::supports(&first, &value)
  } else {
    crate::impls::css_values::supports_condition(&first)
  };
  rv.set_bool(result);
  Ok(())
});

h!(css_escape(scope, args, rv) {
  let text = arg_string(scope, args, 0)?;
  let mut out = String::new();
  for (index, character) in text.chars().enumerate() {
    if character.is_ascii_alphanumeric() && !(index == 0 && character.is_ascii_digit()) || character == '-' || character == '_' || (character as u32) > 0x7f {
      out.push(character);
    } else if index == 0 && character.is_ascii_digit() {
      out.push_str(&format!("\\{:x} ", character as u32));
    } else {
      out.push('\\');
      out.push(character);
    }
  }
  set_str(scope, rv, &out)
});

pub fn entries() -> Vec<Entry> {
    use Kind::*;
    let mut out: Vec<Entry> = vec![
        (
            "CSSStyleDeclaration",
            "getPropertyValue",
            Method,
            get_property_value,
        ),
        (
            "CSSStyleDeclaration",
            "getPropertyPriority",
            Method,
            get_property_priority,
        ),
        ("CSSStyleDeclaration", "setProperty", Method, set_property),
        (
            "CSSStyleDeclaration",
            "removeProperty",
            Method,
            remove_property,
        ),
        ("CSSStyleDeclaration", "cssText", Get, css_text),
        ("CSSStyleDeclaration", "cssText", Set, set_css_text),
        ("CSSStyleDeclaration", "length", Get, decl_length),
        ("CSSStyleDeclaration", "item", Method, decl_item),
        ("CSSStyleDeclaration", "parentRule", Get, decl_parent_rule),
        ("CSSStyleDeclaration", "cssFloat", Get, named_style_get),
        ("CSSStyleDeclaration", "cssFloat", Set, named_style_set),
        ("HTMLElement", "style", Get, element_style),
        ("HTMLElement", "style", Set, element_set_style),
        ("SVGElement", "style", Get, element_style),
        ("SVGElement", "style", Set, element_set_style),
        ("MathMLElement", "style", Get, element_style),
        ("StyleSheet", "ownerNode", Get, sheet_owner_node),
        ("StyleSheet", "type", Get, sheet_type),
        ("StyleSheet", "href", Get, sheet_null),
        ("StyleSheet", "title", Get, sheet_null),
        ("StyleSheet", "parentStyleSheet", Get, sheet_null),
        ("StyleSheet", "disabled", Get, sheet_disabled),
        ("StyleSheet", "media", Get, sheet_media),
        ("CSSStyleSheet", "cssRules", Get, sheet_css_rules),
        ("CSSStyleSheet", "rules", Get, sheet_css_rules),
        ("CSSStyleSheet", "ownerRule", Get, sheet_null),
        ("CSSStyleSheet", "insertRule", Method, sheet_insert_rule),
        ("CSSStyleSheet", "deleteRule", Method, sheet_delete_rule),
        ("CSSRule", "type", Get, rule_type),
        ("CSSRule", "parentRule", Get, rule_parent_rule),
        ("CSSRule", "parentStyleSheet", Get, rule_parent_sheet),
        ("CSSRule", "cssText", Get, rule_css_text),
        ("CSSStyleRule", "selectorText", Get, rule_selector_text),
        ("CSSStyleRule", "style", Get, rule_style),
        ("CSSStyleRule", "cssRules", Get, rule_css_rules),
        ("CSSGroupingRule", "cssRules", Get, rule_css_rules),
        (
            "CSSConditionRule",
            "conditionText",
            Get,
            rule_condition_text,
        ),
        ("CSSMediaRule", "media", Get, rule_media),
        ("CSSKeyframesRule", "name", Get, keyframes_name),
        ("CSSKeyframesRule", "cssRules", Get, rule_css_rules),
        ("CSSKeyframeRule", "keyText", Get, keyframe_key),
        ("CSSKeyframeRule", "style", Get, rule_style),
        ("CSSFontFaceRule", "style", Get, rule_style),
        ("HTMLStyleElement", "sheet", Get, style_element_sheet),
        ("CSS", "supports", StaticMethod, css_supports),
        ("CSS", "escape", StaticMethod, css_escape),
    ];
    out.push(("CSSStyleSheet", "replaceSync", Method, sheet_null));
    out
}

pub fn style_names() -> &'static Vec<String> {
    crate::machine::memo(crate::machine::Slot::StyleNames, || {
        crate::shape::shape()
            .instances
            .get("style")
            .map(|style| {
                style
                    .props
                    .iter()
                    .map(|prop| prop.name().to_string())
                    .collect()
            })
            .unwrap_or_default()
    })
}

fn style_name_set() -> &'static std::collections::HashSet<String> {
    crate::machine::memo(crate::machine::Slot::StyleSet, || {
        style_names().iter().cloned().collect()
    })
}

fn css_property(name: &str) -> Option<String> {
    if style_name_set().contains(name) {
        return Some(camel_to_dashed(name));
    }
    if name.contains('-') {
        let mut camel = String::new();
        let mut upper = false;
        for character in name.trim_start_matches('-').chars() {
            if character == '-' {
                upper = true;
            } else if upper {
                camel.push(character.to_ascii_uppercase());
                upper = false;
            } else {
                camel.push(character);
            }
        }
        if style_name_set().contains(&camel) {
            return Some(name.to_string());
        }
    }
    None
}

pub fn style_named_get<'s, 'i>(
    scope: &mut v8::PinScope<'s, 'i>,
    key: v8::Local<'s, v8::Name>,
    args: v8::PropertyCallbackArguments<'s>,
    mut rv: v8::ReturnValue<v8::Value>,
) -> v8::Intercepted {
    if key.is_symbol() {
        return v8::Intercepted::kNo;
    }
    let name = key.to_rust_string_lossy(scope);
    let Some(property) = css_property(&name) else {
        return v8::Intercepted::kNo;
    };
    let Some(id) = host::obj_id(scope, args.holder()) else {
        return v8::Intercepted::kNo;
    };
    let Some(declarations) = decl_of(id) else {
        return v8::Intercepted::kNo;
    };
    let value = crate::impls::css_values::property_value(&declarations, &property);
    rv.set(v8_str(scope, &value).into());
    v8::Intercepted::kYes
}

pub fn style_named_set<'s, 'i>(
    scope: &mut v8::PinScope<'s, 'i>,
    key: v8::Local<'s, v8::Name>,
    value: v8::Local<'s, v8::Value>,
    args: v8::PropertyCallbackArguments<'s>,
    _rv: v8::ReturnValue<v8::Boolean>,
) -> v8::Intercepted {
    if key.is_symbol() {
        return v8::Intercepted::kNo;
    }
    let name = key.to_rust_string_lossy(scope);
    let Some(property) = css_property(&name) else {
        return v8::Intercepted::kNo;
    };
    let Some(id) = host::obj_id(scope, args.holder()) else {
        return v8::Intercepted::kNo;
    };
    let text = if value.is_null() {
        String::new()
    } else {
        value.to_rust_string_lossy(scope)
    };
    if let Err(error) = update_decl(scope, id, |declarations| {
        set_property_value(declarations, &property, &text, false)
    }) {
        crate::bindings::throw(scope, error);
    }
    v8::Intercepted::kYes
}

pub fn style_named_query<'s, 'i>(
    scope: &mut v8::PinScope<'s, 'i>,
    key: v8::Local<'s, v8::Name>,
    _args: v8::PropertyCallbackArguments<'s>,
    mut rv: v8::ReturnValue<v8::Integer>,
) -> v8::Intercepted {
    if key.is_symbol() {
        return v8::Intercepted::kNo;
    }
    let name = key.to_rust_string_lossy(scope);
    if css_property(&name).is_none() {
        return v8::Intercepted::kNo;
    }
    rv.set_int32(v8::PropertyAttribute::NONE.as_u32() as i32);
    v8::Intercepted::kYes
}

pub fn style_named_enumerator<'s, 'i>(
    scope: &mut v8::PinScope<'s, 'i>,
    _args: v8::PropertyCallbackArguments<'s>,
    mut rv: v8::ReturnValue<v8::Array>,
) {
    let names: Vec<v8::Local<v8::Value>> = style_names()
        .iter()
        .map(|name| v8_str(scope, name).into())
        .collect();
    rv.set(v8::Array::new_with_elements(scope, &names));
}
