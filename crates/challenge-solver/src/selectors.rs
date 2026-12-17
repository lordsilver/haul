use crate::dom::{Dom, NodeData, NodeId, Ns};

#[derive(Clone, Debug)]
pub enum AttrOp {
    Exists,
    Equals,
    Includes,
    Dash,
    Prefix,
    Suffix,
    Substring,
}

#[derive(Clone, Debug)]
pub enum Simple {
    Type(String),
    Universal,
    Id(String),
    Class(String),
    Attr {
        name: String,
        op: AttrOp,
        value: String,
        insensitive: bool,
    },
    Pseudo(String),
    Not(Vec<Complex>),
    Is(Vec<Complex>),
    Where(Vec<Complex>),
    Has(Vec<Complex>),
    Nth {
        a: i32,
        b: i32,
        last: bool,
        of_type: bool,
    },
    PseudoElement(String),
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Combinator {
    Descendant,
    Child,
    Next,
    Subsequent,
}

#[derive(Clone, Debug)]
pub struct Complex {
    pub compounds: Vec<Vec<Simple>>,
    pub combinators: Vec<Combinator>,
}

pub type SelectorList = Vec<Complex>;

struct Parser<'a> {
    chars: Vec<char>,
    pos: usize,
    _source: &'a str,
}

fn is_ident_char(character: char) -> bool {
    character.is_alphanumeric() || character == '-' || character == '_' || (character as u32) > 0x7f
}

impl<'a> Parser<'a> {
    fn peek(&self) -> Option<char> {
        self.chars.get(self.pos).copied()
    }

    fn skip_ws(&mut self) -> bool {
        let start = self.pos;
        while matches!(self.peek(), Some(character) if character.is_whitespace()) {
            self.pos += 1;
        }
        self.pos > start
    }

    fn ident(&mut self) -> Option<String> {
        let mut out = String::new();
        if self.peek() == Some('-') {
            out.push('-');
            self.pos += 1;
        }
        loop {
            match self.peek() {
                Some('\\') => {
                    self.pos += 1;
                    let mut hex = String::new();
                    while hex.len() < 6
                        && matches!(self.peek(), Some(character) if character.is_ascii_hexdigit())
                    {
                        hex.push(self.peek().unwrap());
                        self.pos += 1;
                    }
                    if hex.is_empty() {
                        let character = self.peek()?;
                        out.push(character);
                        self.pos += 1;
                    } else {
                        out.push(
                            char::from_u32(u32::from_str_radix(&hex, 16).ok()?)
                                .unwrap_or('\u{fffd}'),
                        );
                        if matches!(self.peek(), Some(character) if character.is_whitespace()) {
                            self.pos += 1;
                        }
                    }
                }
                Some(character) if is_ident_char(character) => {
                    out.push(character);
                    self.pos += 1;
                }
                _ => break,
            }
        }
        if out.is_empty()
            || out == "-"
            || out
                .chars()
                .next()
                .map(|first| first.is_ascii_digit())
                .unwrap_or(false)
            || (out.starts_with('-')
                && out
                    .chars()
                    .nth(1)
                    .map(|second| second.is_ascii_digit())
                    .unwrap_or(false))
        {
            return None;
        }
        Some(out)
    }

    fn string(&mut self) -> Option<String> {
        let quote = self.peek()?;
        self.pos += 1;
        let mut out = String::new();
        loop {
            let character = self.peek()?;
            self.pos += 1;
            if character == quote {
                return Some(out);
            }
            if character == '\\' {
                let next = self.peek()?;
                self.pos += 1;
                out.push(next);
            } else {
                out.push(character);
            }
        }
    }

    fn list(&mut self, relative: bool) -> Option<SelectorList> {
        let mut out = Vec::new();
        loop {
            self.skip_ws();
            out.push(self.complex(relative)?);
            self.skip_ws();
            match self.peek() {
                Some(',') => self.pos += 1,
                _ => return Some(out),
            }
        }
    }

    fn complex(&mut self, relative: bool) -> Option<Complex> {
        let mut compounds = Vec::new();
        let mut combinators = Vec::new();
        if relative {
            self.skip_ws();
            if let Some(combinator) = self.combinator_char() {
                compounds.push(vec![Simple::Pseudo("scope".into())]);
                combinators.push(combinator);
                self.skip_ws();
            }
        }
        compounds.push(self.compound()?);
        loop {
            let had_ws = self.skip_ws();
            match self.peek() {
                None | Some(',') | Some(')') => break,
                _ => {}
            }
            let combinator = match self.combinator_char() {
                Some(combinator) => {
                    self.skip_ws();
                    combinator
                }
                None if had_ws => Combinator::Descendant,
                None => return None,
            };
            combinators.push(combinator);
            compounds.push(self.compound()?);
        }
        Some(Complex {
            compounds,
            combinators,
        })
    }

    fn combinator_char(&mut self) -> Option<Combinator> {
        let combinator = match self.peek()? {
            '>' => Combinator::Child,
            '+' => Combinator::Next,
            '~' => Combinator::Subsequent,
            _ => return None,
        };
        self.pos += 1;
        Some(combinator)
    }

    fn compound(&mut self) -> Option<Vec<Simple>> {
        let mut out = Vec::new();
        match self.peek() {
            Some('*') => {
                self.pos += 1;
                out.push(Simple::Universal);
            }
            Some(character) if is_ident_char(character) || character == '\\' => {
                out.push(Simple::Type(self.ident()?))
            }
            _ => {}
        }
        loop {
            match self.peek() {
                Some('#') => {
                    self.pos += 1;
                    let mut name = String::new();
                    while matches!(self.peek(), Some(character) if is_ident_char(character)) {
                        name.push(self.peek().unwrap());
                        self.pos += 1;
                    }
                    if name.is_empty() {
                        return None;
                    }
                    out.push(Simple::Id(name));
                }
                Some('.') => {
                    self.pos += 1;
                    out.push(Simple::Class(self.ident()?));
                }
                Some('[') => {
                    self.pos += 1;
                    self.skip_ws();
                    let name = self.ident()?;
                    self.skip_ws();
                    let op = match self.peek()? {
                        ']' => {
                            self.pos += 1;
                            out.push(Simple::Attr {
                                name,
                                op: AttrOp::Exists,
                                value: String::new(),
                                insensitive: false,
                            });
                            continue;
                        }
                        '=' => AttrOp::Equals,
                        '~' => AttrOp::Includes,
                        '|' => AttrOp::Dash,
                        '^' => AttrOp::Prefix,
                        '$' => AttrOp::Suffix,
                        '*' => AttrOp::Substring,
                        _ => return None,
                    };
                    self.pos += 1;
                    if !matches!(op, AttrOp::Equals) {
                        if self.peek() != Some('=') {
                            return None;
                        }
                        self.pos += 1;
                    }
                    self.skip_ws();
                    let value = match self.peek()? {
                        '"' | '\'' => self.string()?,
                        _ => self.ident()?,
                    };
                    self.skip_ws();
                    let mut insensitive = false;
                    if matches!(self.peek(), Some('i') | Some('I') | Some('s') | Some('S')) {
                        insensitive = matches!(self.peek(), Some('i') | Some('I'));
                        self.pos += 1;
                        self.skip_ws();
                    }
                    if self.peek() != Some(']') {
                        return None;
                    }
                    self.pos += 1;
                    out.push(Simple::Attr {
                        name,
                        op,
                        value,
                        insensitive,
                    });
                }
                Some(':') => {
                    self.pos += 1;
                    if self.peek() == Some(':') {
                        self.pos += 1;
                        out.push(Simple::PseudoElement(self.ident()?.to_ascii_lowercase()));
                        continue;
                    }
                    let name = self.ident()?.to_ascii_lowercase();
                    if self.peek() == Some('(') {
                        self.pos += 1;
                        let simple = match name.as_str() {
                            "not" => Simple::Not(self.list(false)?),
                            "is" | "matches" | "-webkit-any" => Simple::Is(self.list(false)?),
                            "where" => Simple::Where(self.list(false)?),
                            "has" => Simple::Has(self.list(true)?),
                            "nth-child" | "nth-last-child" | "nth-of-type" | "nth-last-of-type" => {
                                self.skip_ws();
                                let (a, b) = self.nth()?;
                                self.skip_ws();
                                Simple::Nth {
                                    a,
                                    b,
                                    last: name.contains("last"),
                                    of_type: name.ends_with("of-type"),
                                }
                            }
                            "lang" | "dir" => {
                                self.skip_ws();
                                let value = self.ident()?;
                                self.skip_ws();
                                Simple::Pseudo(format!("{name}({value})"))
                            }
                            _ => return None,
                        };
                        self.skip_ws();
                        if self.peek() != Some(')') {
                            return None;
                        }
                        self.pos += 1;
                        out.push(simple);
                    } else {
                        let known = matches!(
                            name.as_str(),
                            "first-child"
                                | "last-child"
                                | "only-child"
                                | "first-of-type"
                                | "last-of-type"
                                | "only-of-type"
                                | "empty"
                                | "root"
                                | "scope"
                                | "checked"
                                | "disabled"
                                | "enabled"
                                | "link"
                                | "any-link"
                                | "visited"
                                | "hover"
                                | "active"
                                | "focus"
                                | "focus-visible"
                                | "focus-within"
                                | "target"
                                | "defined"
                                | "required"
                                | "optional"
                                | "read-only"
                                | "read-write"
                                | "placeholder-shown"
                                | "indeterminate"
                                | "default"
                                | "valid"
                                | "invalid"
                                | "in-range"
                                | "out-of-range"
                                | "autofill"
                                | "-webkit-autofill"
                                | "fullscreen"
                                | "modal"
                                | "popover-open"
                                | "open"
                                | "closed"
                                | "playing"
                                | "paused"
                                | "host"
                                | "before"
                                | "after"
                                | "first-line"
                                | "first-letter"
                        );
                        if !known {
                            return None;
                        }
                        if matches!(
                            name.as_str(),
                            "before" | "after" | "first-line" | "first-letter"
                        ) {
                            out.push(Simple::PseudoElement(name));
                        } else {
                            out.push(Simple::Pseudo(name));
                        }
                    }
                }
                _ => break,
            }
        }
        if out.is_empty() { None } else { Some(out) }
    }

    fn nth(&mut self) -> Option<(i32, i32)> {
        let mut text = String::new();
        while let Some(character) = self.peek() {
            if character == ')' {
                break;
            }
            text.push(character);
            self.pos += 1;
        }
        let text: String = text
            .chars()
            .filter(|character| !character.is_whitespace())
            .collect::<String>()
            .to_ascii_lowercase();
        match text.as_str() {
            "odd" => return Some((2, 1)),
            "even" => return Some((2, 0)),
            _ => {}
        }
        if let Some(index) = text.find('n') {
            let a_text = &text[..index];
            let a = match a_text {
                "" | "+" => 1,
                "-" => -1,
                other => other.parse().ok()?,
            };
            let b_text = &text[index + 1..];
            let b = if b_text.is_empty() {
                0
            } else {
                b_text.trim_start_matches('+').parse().ok()?
            };
            Some((a, b))
        } else {
            Some((0, text.trim_start_matches('+').parse().ok()?))
        }
    }
}

pub fn parse(source: &str) -> Option<SelectorList> {
    let mut parser = Parser {
        chars: source.chars().collect(),
        pos: 0,
        _source: source,
    };
    let list = parser.list(false)?;
    parser.skip_ws();
    if parser.pos != parser.chars.len() {
        return None;
    }
    Some(list)
}

fn element_index(dom: &Dom, node: NodeId, last: bool, of_type: bool) -> i32 {
    let local = dom.local_name(node).to_string();
    let mut count = 1;
    let mut current = if last {
        dom.node(node).next
    } else {
        dom.node(node).prev
    };
    while let Some(id) = current {
        if dom.node(id).is_element() && (!of_type || dom.local_name(id) == local) {
            count += 1;
        }
        current = if last {
            dom.node(id).next
        } else {
            dom.node(id).prev
        };
    }
    count
}

fn attr_value<'a>(dom: &'a Dom, node: NodeId, name: &str) -> Option<&'a str> {
    let element = dom.node(node).element()?;
    let lower = element.ns == Ns::Html;
    element
        .attrs
        .iter()
        .find(|attr| {
            if lower {
                attr.qualified().eq_ignore_ascii_case(name)
            } else {
                attr.qualified() == name
            }
        })
        .map(|attr| attr.value.as_str())
}

fn matches_simple(dom: &Dom, simple: &Simple, node: NodeId, scope: Option<NodeId>) -> bool {
    let Some(element) = dom.node(node).element() else {
        return false;
    };
    match simple {
        Simple::Universal => true,
        Simple::Type(name) => {
            if element.ns == Ns::Html {
                element.local.eq_ignore_ascii_case(name)
            } else {
                element.local == *name
            }
        }
        Simple::Id(id) => dom.attr(node, "id") == Some(id.as_str()),
        Simple::Class(class) => dom.class_names(node).iter().any(|own| own == class),
        Simple::Attr {
            name,
            op,
            value,
            insensitive,
        } => {
            let Some(actual) = attr_value(dom, node, name) else {
                return false;
            };
            let (actual, value) = if *insensitive {
                (actual.to_ascii_lowercase(), value.to_ascii_lowercase())
            } else {
                (actual.to_string(), value.clone())
            };
            match op {
                AttrOp::Exists => true,
                AttrOp::Equals => actual == value,
                AttrOp::Includes => actual.split_ascii_whitespace().any(|token| token == value),
                AttrOp::Dash => actual == value || actual.starts_with(&format!("{value}-")),
                AttrOp::Prefix => !value.is_empty() && actual.starts_with(&value),
                AttrOp::Suffix => !value.is_empty() && actual.ends_with(&value),
                AttrOp::Substring => !value.is_empty() && actual.contains(&value),
            }
        }
        Simple::Pseudo(name) => match name.as_str() {
            "first-child" => {
                dom.node(node).parent.is_some() && element_index(dom, node, false, false) == 1
            }
            "last-child" => {
                dom.node(node).parent.is_some() && element_index(dom, node, true, false) == 1
            }
            "only-child" => {
                dom.node(node).parent.is_some()
                    && element_index(dom, node, false, false) == 1
                    && element_index(dom, node, true, false) == 1
            }
            "first-of-type" => element_index(dom, node, false, true) == 1,
            "last-of-type" => element_index(dom, node, true, true) == 1,
            "only-of-type" => {
                element_index(dom, node, false, true) == 1
                    && element_index(dom, node, true, true) == 1
            }
            "empty" => dom
                .children(node)
                .iter()
                .all(|child| match &dom.node(*child).data {
                    NodeData::Text(text) => text.is_empty(),
                    NodeData::Comment(_) | NodeData::ProcessingInstruction { .. } => true,
                    _ => false,
                }),
            "root" => dom
                .node(node)
                .parent
                .map(|parent| matches!(dom.node(parent).data, NodeData::Document(_)))
                .unwrap_or(false),
            "scope" => match scope {
                Some(scope) if dom.node(scope).is_element() => scope == node,
                _ => dom
                    .node(node)
                    .parent
                    .map(|parent| matches!(dom.node(parent).data, NodeData::Document(_)))
                    .unwrap_or(false),
            },
            "checked" => {
                element.ns == Ns::Html
                    && ((element.local == "input"
                        && element
                            .checked
                            .unwrap_or(dom.attr(node, "checked").is_some()))
                        || (element.local == "option" && dom.attr(node, "selected").is_some()))
            }
            "disabled" => {
                element.ns == Ns::Html
                    && matches!(
                        element.local.as_str(),
                        "button"
                            | "input"
                            | "select"
                            | "textarea"
                            | "optgroup"
                            | "option"
                            | "fieldset"
                    )
                    && dom.attr(node, "disabled").is_some()
            }
            "enabled" => {
                element.ns == Ns::Html
                    && matches!(
                        element.local.as_str(),
                        "button"
                            | "input"
                            | "select"
                            | "textarea"
                            | "optgroup"
                            | "option"
                            | "fieldset"
                    )
                    && dom.attr(node, "disabled").is_none()
            }
            "link" | "any-link" => {
                element.ns == Ns::Html
                    && matches!(element.local.as_str(), "a" | "area")
                    && dom.attr(node, "href").is_some()
            }
            "defined" => true,
            "required" => dom.attr(node, "required").is_some(),
            "optional" => {
                matches!(element.local.as_str(), "input" | "select" | "textarea")
                    && dom.attr(node, "required").is_none()
            }
            "read-write" => {
                matches!(element.local.as_str(), "input" | "textarea")
                    && dom.attr(node, "readonly").is_none()
            }
            "read-only" => {
                !(matches!(element.local.as_str(), "input" | "textarea")
                    && dom.attr(node, "readonly").is_none())
            }
            "open" => dom.attr(node, "open").is_some(),
            _ => false,
        },
        Simple::Not(list) => !list
            .iter()
            .any(|complex| matches_complex(dom, complex, node, scope)),
        Simple::Is(list) | Simple::Where(list) => list
            .iter()
            .any(|complex| matches_complex(dom, complex, node, scope)),
        Simple::Has(list) => dom.descendants(node).into_iter().any(|descendant| {
            dom.node(descendant).is_element()
                && list
                    .iter()
                    .any(|complex| matches_complex(dom, complex, descendant, Some(node)))
        }),
        Simple::Nth {
            a,
            b,
            last,
            of_type,
        } => {
            if dom.node(node).parent.is_none() {
                return false;
            }
            let index = element_index(dom, node, *last, *of_type);
            if *a == 0 {
                index == *b
            } else {
                let diff = index - b;
                diff % a == 0 && diff / a >= 0
            }
        }
        Simple::PseudoElement(_) => false,
    }
}

fn matches_compound(dom: &Dom, compound: &[Simple], node: NodeId, scope: Option<NodeId>) -> bool {
    compound
        .iter()
        .all(|simple| matches_simple(dom, simple, node, scope))
}

fn matches_from(
    dom: &Dom,
    complex: &Complex,
    index: usize,
    node: NodeId,
    scope: Option<NodeId>,
) -> bool {
    if !matches_compound(dom, &complex.compounds[index], node, scope) {
        return false;
    }
    if index == 0 {
        return true;
    }
    match complex.combinators[index - 1] {
        Combinator::Child => dom
            .parent_element(node)
            .map(|parent| matches_from(dom, complex, index - 1, parent, scope))
            .unwrap_or(false),
        Combinator::Descendant => {
            let mut current = dom.parent_element(node);
            while let Some(parent) = current {
                if matches_from(dom, complex, index - 1, parent, scope) {
                    return true;
                }
                current = dom.parent_element(parent);
            }
            false
        }
        Combinator::Next => {
            let mut current = dom.node(node).prev;
            while let Some(id) = current {
                if dom.node(id).is_element() {
                    return matches_from(dom, complex, index - 1, id, scope);
                }
                current = dom.node(id).prev;
            }
            false
        }
        Combinator::Subsequent => {
            let mut current = dom.node(node).prev;
            while let Some(id) = current {
                if dom.node(id).is_element() && matches_from(dom, complex, index - 1, id, scope) {
                    return true;
                }
                current = dom.node(id).prev;
            }
            false
        }
    }
}

pub fn matches_complex(dom: &Dom, complex: &Complex, node: NodeId, scope: Option<NodeId>) -> bool {
    matches_from(dom, complex, complex.compounds.len() - 1, node, scope)
}

pub fn matches(dom: &Dom, list: &SelectorList, node: NodeId, scope: Option<NodeId>) -> bool {
    list.iter()
        .any(|complex| matches_complex(dom, complex, node, scope))
}

fn serialize_ident(text: &str, out: &mut String) {
    for (index, character) in text.chars().enumerate() {
        if is_ident_char(character) && !(index == 0 && character.is_ascii_digit()) {
            out.push(character);
        } else {
            out.push('\\');
            out.push(character);
        }
    }
}

fn serialize_string(text: &str, out: &mut String) {
    out.push('"');
    for character in text.chars() {
        match character {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            other => out.push(other),
        }
    }
    out.push('"');
}

fn serialize_simple(simple: &Simple, out: &mut String) {
    match simple {
        Simple::Universal => out.push('*'),
        Simple::Type(name) => serialize_ident(name, out),
        Simple::Id(id) => {
            out.push('#');
            serialize_ident(id, out);
        }
        Simple::Class(class) => {
            out.push('.');
            serialize_ident(class, out);
        }
        Simple::Attr {
            name,
            op,
            value,
            insensitive,
        } => {
            out.push('[');
            serialize_ident(name, out);
            let symbol = match op {
                AttrOp::Exists => "",
                AttrOp::Equals => "=",
                AttrOp::Includes => "~=",
                AttrOp::Dash => "|=",
                AttrOp::Prefix => "^=",
                AttrOp::Suffix => "$=",
                AttrOp::Substring => "*=",
            };
            if !symbol.is_empty() {
                out.push_str(symbol);
                serialize_string(value, out);
                if *insensitive {
                    out.push_str(" i");
                }
            }
            out.push(']');
        }
        Simple::Pseudo(name) => {
            out.push(':');
            out.push_str(name);
        }
        Simple::PseudoElement(name) => {
            out.push_str("::");
            out.push_str(name);
        }
        Simple::Not(list) => {
            out.push_str(":not(");
            out.push_str(&serialize(list));
            out.push(')');
        }
        Simple::Is(list) => {
            out.push_str(":is(");
            out.push_str(&serialize(list));
            out.push(')');
        }
        Simple::Where(list) => {
            out.push_str(":where(");
            out.push_str(&serialize(list));
            out.push(')');
        }
        Simple::Has(list) => {
            out.push_str(":has(");
            out.push_str(&serialize(list));
            out.push(')');
        }
        Simple::Nth {
            a,
            b,
            last,
            of_type,
        } => {
            out.push_str(match (last, of_type) {
                (false, false) => ":nth-child(",
                (true, false) => ":nth-last-child(",
                (false, true) => ":nth-of-type(",
                (true, true) => ":nth-last-of-type(",
            });
            let text = match (a, b) {
                (2, 1) => "odd".to_string(),
                (2, 0) => "even".to_string(),
                (0, b) => b.to_string(),
                (a, 0) => format!(
                    "{}n",
                    if *a == 1 {
                        String::new()
                    } else if *a == -1 {
                        "-".to_string()
                    } else {
                        a.to_string()
                    }
                ),
                (a, b) => format!(
                    "{}n{}{}",
                    if *a == 1 {
                        String::new()
                    } else if *a == -1 {
                        "-".to_string()
                    } else {
                        a.to_string()
                    },
                    if *b > 0 { "+" } else { "" },
                    b
                ),
            };
            out.push_str(&text);
            out.push(')');
        }
    }
}

pub fn serialize(list: &SelectorList) -> String {
    let mut parts = Vec::new();
    for complex in list {
        let mut out = String::new();
        for (index, compound) in complex.compounds.iter().enumerate() {
            if index > 0 {
                out.push_str(match complex.combinators[index - 1] {
                    Combinator::Descendant => " ",
                    Combinator::Child => " > ",
                    Combinator::Next => " + ",
                    Combinator::Subsequent => " ~ ",
                });
            }
            for simple in compound {
                serialize_simple(simple, &mut out);
            }
        }
        parts.push(out);
    }
    parts.join(", ")
}
