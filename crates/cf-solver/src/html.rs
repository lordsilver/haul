use crate::dom::{Attribute, Dom, NodeData, NodeId, Ns};
use crate::host::{self, dom, dom_mut};
use html5ever::tendril::{StrTendril, TendrilSink};
use html5ever::tokenizer::{BufferQueue, Tokenizer, TokenizerOpts};
use html5ever::tree_builder::{
    ElemName, ElementFlags, NodeOrText, QuirksMode, TreeBuilder, TreeBuilderOpts, TreeSink,
};
use html5ever::{LocalName, Namespace, QualName, TokenizerResult};
use std::borrow::Cow;
use std::cell::{Cell, RefCell};
use std::collections::HashMap;

pub struct Sink {
    doc: NodeId,
    line: Cell<u64>,
    pub script_lines: RefCell<HashMap<NodeId, u64>>,
    names: RefCell<HashMap<NodeId, QualName>>,
}

#[derive(Debug)]
pub struct Name(QualName);

impl ElemName for Name {
    fn ns(&self) -> &Namespace {
        &self.0.ns
    }
    fn local_name(&self) -> &LocalName {
        &self.0.local
    }
}

fn ns_of(namespace: &Namespace) -> Ns {
    Ns::from_uri(namespace.as_ref())
}

fn qual_name(dom: &Dom, node: NodeId) -> QualName {
    match dom.node(node).element() {
        Some(element) => QualName::new(
            element.prefix.as_deref().map(Into::into),
            Namespace::from(element.ns.uri().unwrap_or("")),
            LocalName::from(element.local.as_str()),
        ),
        None => QualName::new(None, Namespace::from(""), LocalName::from("")),
    }
}

fn convert_attrs(attrs: Vec<html5ever::Attribute>) -> Vec<Attribute> {
    attrs
        .into_iter()
        .map(|attr| Attribute {
            ns: if attr.name.ns.is_empty() {
                None
            } else {
                Some(attr.name.ns.to_string())
            },
            prefix: attr.name.prefix.map(|prefix| prefix.to_string()),
            local: attr.name.local.to_string(),
            value: attr.value.to_string(),
        })
        .collect()
}

impl Sink {
    pub fn new(doc: NodeId) -> Self {
        Sink {
            doc,
            line: Cell::new(1),
            script_lines: RefCell::new(HashMap::new()),
            names: RefCell::new(HashMap::new()),
        }
    }

    fn append_text(&self, parent: NodeId, before: Option<NodeId>, text: &str) {
        dom_mut(|dom| {
            let previous = match before {
                Some(reference) => dom.node(reference).prev,
                None => dom.node(parent).last_child,
            };
            if let Some(previous) = previous
                && let NodeData::Text(existing) = &mut dom.node_mut(previous).data
            {
                existing.push_str(text);
                return;
            }
            let doc = dom.node(parent).doc;
            let node = dom.add(doc, NodeData::Text(text.to_string()));
            dom.insert(parent, node, before);
        });
    }
}

impl TreeSink for Sink {
    type Handle = NodeId;
    type Output = NodeId;
    type ElemName<'a> = Name;

    fn finish(self) -> NodeId {
        self.doc
    }

    fn parse_error(&self, _msg: Cow<'static, str>) {}

    fn get_document(&self) -> NodeId {
        self.doc
    }

    fn elem_name<'a>(&'a self, target: &'a NodeId) -> Name {
        if let Some(name) = self.names.borrow().get(target) {
            return Name(name.clone());
        }
        let name = dom(|dom| qual_name(dom, *target));
        self.names.borrow_mut().insert(*target, name.clone());
        Name(name)
    }

    fn create_element(
        &self,
        name: QualName,
        attrs: Vec<html5ever::Attribute>,
        _flags: ElementFlags,
    ) -> NodeId {
        let ns = ns_of(&name.ns);
        let node = dom_mut(|dom| {
            let node = dom.create_element(
                self.doc,
                ns,
                &name.local,
                name.prefix.as_ref().map(|prefix| prefix.to_string()),
                convert_attrs(attrs),
            );
            if let Some(element) = dom.node_mut(node).element_mut() {
                element.parser_inserted = true;
            }
            node
        });
        if ns == Ns::Html && &*name.local == "script" {
            self.script_lines.borrow_mut().insert(node, self.line.get());
        }
        self.names.borrow_mut().insert(node, name);
        node
    }

    fn create_comment(&self, text: StrTendril) -> NodeId {
        dom_mut(|dom| dom.add(self.doc, NodeData::Comment(text.to_string())))
    }

    fn create_pi(&self, target: StrTendril, data: StrTendril) -> NodeId {
        dom_mut(|dom| {
            dom.add(
                self.doc,
                NodeData::ProcessingInstruction {
                    target: target.to_string(),
                    data: data.to_string(),
                },
            )
        })
    }

    fn append(&self, parent: &NodeId, child: NodeOrText<NodeId>) {
        match child {
            NodeOrText::AppendNode(node) => dom_mut(|dom| dom.insert(*parent, node, None)),
            NodeOrText::AppendText(text) => self.append_text(*parent, None, &text),
        }
    }

    fn append_based_on_parent_node(
        &self,
        element: &NodeId,
        prev_element: &NodeId,
        child: NodeOrText<NodeId>,
    ) {
        let has_parent = dom(|dom| dom.node(*element).parent.is_some());
        if has_parent {
            self.append_before_sibling(element, child);
        } else {
            self.append(prev_element, child);
        }
    }

    fn append_doctype_to_document(
        &self,
        name: StrTendril,
        public_id: StrTendril,
        system_id: StrTendril,
    ) {
        dom_mut(|dom| {
            let node = dom.add(
                self.doc,
                NodeData::Doctype {
                    name: name.to_string(),
                    public_id: public_id.to_string(),
                    system_id: system_id.to_string(),
                },
            );
            dom.insert(self.doc, node, None);
        });
    }

    fn mark_script_already_started(&self, node: &NodeId) {
        dom_mut(|dom| {
            if let Some(element) = dom.node_mut(*node).element_mut() {
                element.already_started = true;
            }
        });
    }

    fn get_template_contents(&self, target: &NodeId) -> NodeId {
        dom(|dom| {
            dom.node(*target)
                .element()
                .and_then(|element| element.template_content)
                .unwrap_or(*target)
        })
    }

    fn same_node(&self, x: &NodeId, y: &NodeId) -> bool {
        x == y
    }

    fn set_quirks_mode(&self, mode: QuirksMode) {
        dom_mut(|dom| {
            if let NodeData::Document(data) = &mut dom.node_mut(self.doc).data {
                data.quirks = mode == QuirksMode::Quirks;
            }
        });
    }

    fn append_before_sibling(&self, sibling: &NodeId, new_node: NodeOrText<NodeId>) {
        let parent = dom(|dom| dom.node(*sibling).parent);
        let Some(parent) = parent else { return };
        match new_node {
            NodeOrText::AppendNode(node) => dom_mut(|dom| dom.insert(parent, node, Some(*sibling))),
            NodeOrText::AppendText(text) => self.append_text(parent, Some(*sibling), &text),
        }
    }

    fn add_attrs_if_missing(&self, target: &NodeId, attrs: Vec<html5ever::Attribute>) {
        dom_mut(|dom| {
            if let Some(element) = dom.node_mut(*target).element_mut() {
                for attr in convert_attrs(attrs) {
                    if !element
                        .attrs
                        .iter()
                        .any(|existing| existing.local == attr.local && existing.ns == attr.ns)
                    {
                        element.attrs.push(attr);
                    }
                }
            }
        });
    }

    fn remove_from_parent(&self, target: &NodeId) {
        dom_mut(|dom| {
            if let Some(parent) = dom.node(*target).parent {
                dom.remove(parent, *target);
            }
        });
    }

    fn reparent_children(&self, node: &NodeId, new_parent: &NodeId) {
        dom_mut(|dom| {
            for child in dom.children(*node) {
                dom.insert(*new_parent, child, None);
            }
        });
    }

    fn set_current_line(&self, line_number: u64) {
        self.line.set(line_number);
    }
}

pub fn parse_document<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    doc: NodeId,
    source: &str,
    mut on_script: impl FnMut(&mut v8::PinScope<'s, '_>, NodeId, u64),
) {
    let sink = Sink::new(doc);
    let builder = TreeBuilder::new(
        sink,
        TreeBuilderOpts {
            scripting_enabled: true,
            ..Default::default()
        },
    );
    let tokenizer = Tokenizer::new(builder, TokenizerOpts::default());
    let input = BufferQueue::default();
    input.push_back(StrTendril::from(source));
    loop {
        match tokenizer.feed(&input) {
            TokenizerResult::Done => break,
            TokenizerResult::Script(node) => {
                let line = tokenizer
                    .sink
                    .sink
                    .script_lines
                    .borrow()
                    .get(&node)
                    .copied()
                    .unwrap_or(1);
                crate::impls::node::run_insertion_steps(scope);
                on_script(scope, node, line);
            }
            _ => continue,
        }
    }
    tokenizer.end();
    crate::impls::node::run_insertion_steps(scope);
}

pub fn parse_fragment(doc: NodeId, context_local: &str, context_ns: Ns, source: &str) -> NodeId {
    let scratch = dom_mut(|dom| dom.create_document(None, "about:blank", true));
    let sink = Sink::new(scratch);
    let context = QualName::new(
        None,
        Namespace::from(context_ns.uri().unwrap_or("http://www.w3.org/1999/xhtml")),
        LocalName::from(context_local),
    );
    let parser =
        html5ever::driver::parse_fragment(sink, Default::default(), context, Vec::new(), true);
    let scratch = parser.one(StrTendril::from(source));
    dom_mut(|dom| {
        let fragment = dom.add(doc, NodeData::Fragment);
        let root = dom
            .children(scratch)
            .into_iter()
            .find(|id| dom.node(*id).is_element());
        if let Some(root) = root {
            for child in dom.children(root) {
                dom.insert(fragment, child, None);
            }
        }
        dom.mutations.retain(|mutation| !matches!(mutation, crate::dom::Mutation::ChildList { target, .. } if *target == fragment || Some(*target) == root));
        dom.inserted.clear();
        for id in dom.descendants(fragment) {
            if let Some(element) = dom.node_mut(id).element_mut() {
                element.parser_inserted = false;
                if element.local == "script" {
                    element.already_started = true;
                }
            }
        }
        fragment
    })
}

pub fn parse_inert_document(doc: NodeId, source: &str) {
    let sink = Sink::new(doc);
    let parser = html5ever::driver::parse_document(sink, Default::default());
    parser.one(StrTendril::from(source));
    dom_mut(|dom| {
        dom.inserted.clear();
        dom.mutations.clear();
        for id in dom.descendants(doc) {
            if let Some(element) = dom.node_mut(id).element_mut()
                && element.local == "script"
            {
                element.already_started = true;
            }
        }
    });
}

const VOID: [&str; 16] = [
    "area", "base", "basefont", "bgsound", "br", "col", "embed", "frame", "hr", "img", "input",
    "keygen", "link", "meta", "source", "track",
];
const RAW_TEXT: [&str; 8] = [
    "style",
    "script",
    "xmp",
    "iframe",
    "noembed",
    "noframes",
    "plaintext",
    "noscript",
];

fn escape(text: &str, attribute: bool, out: &mut String) {
    for character in text.chars() {
        match character {
            '&' => out.push_str("&amp;"),
            '\u{a0}' => out.push_str("&nbsp;"),
            '"' if attribute => out.push_str("&quot;"),
            '<' if !attribute => out.push_str("&lt;"),
            '>' if !attribute => out.push_str("&gt;"),
            other => out.push(other),
        }
    }
}

fn serialize_node(dom: &Dom, node: NodeId, out: &mut String) {
    match &dom.node(node).data {
        NodeData::Element(element) => {
            let name = dom.qualified_name(node);
            let name = if element.ns == Ns::Html {
                element.local.clone()
            } else {
                name
            };
            out.push('<');
            out.push_str(&name);
            for attr in &element.attrs {
                out.push(' ');
                let attr_name = match attr.ns.as_deref() {
                    None => attr.local.clone(),
                    Some("http://www.w3.org/XML/1998/namespace") => format!("xml:{}", attr.local),
                    Some("http://www.w3.org/2000/xmlns/") if attr.local == "xmlns" => {
                        "xmlns".to_string()
                    }
                    Some("http://www.w3.org/2000/xmlns/") => format!("xmlns:{}", attr.local),
                    Some("http://www.w3.org/1999/xlink") => format!("xlink:{}", attr.local),
                    Some(_) => attr.qualified(),
                };
                out.push_str(&attr_name);
                out.push_str("=\"");
                escape(&attr.value, true, out);
                out.push('"');
            }
            out.push('>');
            if element.ns == Ns::Html && VOID.contains(&element.local.as_str()) {
                return;
            }
            let content = element.template_content.unwrap_or(node);
            serialize_children(dom, content, out);
            out.push_str("</");
            out.push_str(&name);
            out.push('>');
        }
        NodeData::Text(text) => {
            let raw = dom
                .node(node)
                .parent
                .and_then(|parent| dom.node(parent).element())
                .map(|parent| parent.ns == Ns::Html && RAW_TEXT.contains(&parent.local.as_str()))
                .unwrap_or(false);
            if raw {
                out.push_str(text);
            } else {
                escape(text, false, out);
            }
        }
        NodeData::Comment(text) => {
            out.push_str("<!--");
            out.push_str(text);
            out.push_str("-->");
        }
        NodeData::ProcessingInstruction { target, data } => {
            out.push_str("<?");
            out.push_str(target);
            out.push(' ');
            out.push_str(data);
            out.push('>');
        }
        NodeData::Doctype { name, .. } => {
            out.push_str("<!DOCTYPE ");
            out.push_str(name);
            out.push('>');
        }
        NodeData::Document(_) | NodeData::Fragment | NodeData::ShadowRoot { .. } => {
            serialize_children(dom, node, out)
        }
        NodeData::Attr { .. } => {}
    }
}

pub fn serialize_children(dom: &Dom, node: NodeId, out: &mut String) {
    let mut child = dom.node(node).first_child;
    while let Some(id) = child {
        serialize_node(dom, id, out);
        child = dom.node(id).next;
    }
}

pub fn inner_html(node: NodeId) -> String {
    host::dom(|dom| {
        let mut out = String::new();
        let content = dom
            .node(node)
            .element()
            .and_then(|element| element.template_content)
            .unwrap_or(node);
        serialize_children(dom, content, &mut out);
        out
    })
}

pub fn outer_html(node: NodeId) -> String {
    host::dom(|dom| {
        let mut out = String::new();
        serialize_node(dom, node, &mut out);
        out
    })
}
