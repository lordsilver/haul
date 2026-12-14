pub type NodeId = u32;
pub type RealmId = u32;
pub type ObjId = u32;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Ns {
    Html,
    Svg,
    MathMl,
    None,
}

impl Ns {
    pub fn uri(self) -> Option<&'static str> {
        match self {
            Ns::Html => Some("http://www.w3.org/1999/xhtml"),
            Ns::Svg => Some("http://www.w3.org/2000/svg"),
            Ns::MathMl => Some("http://www.w3.org/1998/Math/MathML"),
            Ns::None => None,
        }
    }

    pub fn from_uri(uri: &str) -> Ns {
        match uri {
            "http://www.w3.org/1999/xhtml" => Ns::Html,
            "http://www.w3.org/2000/svg" => Ns::Svg,
            "http://www.w3.org/1998/Math/MathML" => Ns::MathMl,
            _ => Ns::None,
        }
    }
}

#[derive(Clone, Debug)]
pub struct Attribute {
    pub ns: Option<String>,
    pub prefix: Option<String>,
    pub local: String,
    pub value: String,
}

impl Attribute {
    pub fn qualified(&self) -> String {
        match &self.prefix {
            Some(prefix) => format!("{prefix}:{}", self.local),
            None => self.local.clone(),
        }
    }
}

#[allow(dead_code)]
pub struct ElemData {
    pub ns: Ns,
    pub local: String,
    pub prefix: Option<String>,
    pub attrs: Vec<Attribute>,
    pub shadow: Option<NodeId>,
    pub template_content: Option<NodeId>,
    pub frame: Option<RealmId>,
    pub style: Option<ObjId>,
    pub attr_nodes: Vec<(String, NodeId)>,
    pub already_started: bool,
    pub parser_inserted: bool,
    pub value: Option<String>,
    pub checked: Option<bool>,
    pub sheet: Option<u32>,
}

pub struct DocData {
    pub realm: Option<RealmId>,
    pub url: String,
    pub content_type: String,
    pub ready_state: &'static str,
    pub quirks: bool,
    pub current_script: Option<NodeId>,
    pub is_html: bool,
    pub sheets_dirty: bool,
    pub base_url: Option<String>,
}

pub enum NodeData {
    Document(Box<DocData>),
    Doctype {
        name: String,
        public_id: String,
        system_id: String,
    },
    Element(Box<ElemData>),
    Text(String),
    Comment(String),
    ProcessingInstruction {
        target: String,
        data: String,
    },
    Fragment,
    ShadowRoot {
        host: NodeId,
        open: bool,
    },
    Attr {
        owner: Option<NodeId>,
        ns: Option<String>,
        prefix: Option<String>,
        local: String,
        value: String,
    },
}

pub struct Node {
    pub data: NodeData,
    pub doc: NodeId,
    pub parent: Option<NodeId>,
    pub first_child: Option<NodeId>,
    pub last_child: Option<NodeId>,
    pub prev: Option<NodeId>,
    pub next: Option<NodeId>,
    pub obj: Option<ObjId>,
}

impl Node {
    pub fn node_type(&self) -> u16 {
        match &self.data {
            NodeData::Element(_) => 1,
            NodeData::Attr { .. } => 2,
            NodeData::Text(_) => 3,
            NodeData::ProcessingInstruction { .. } => 7,
            NodeData::Comment(_) => 8,
            NodeData::Document(_) => 9,
            NodeData::Doctype { .. } => 10,
            NodeData::Fragment | NodeData::ShadowRoot { .. } => 11,
        }
    }

    pub fn element(&self) -> Option<&ElemData> {
        match &self.data {
            NodeData::Element(element) => Some(element),
            _ => None,
        }
    }

    pub fn element_mut(&mut self) -> Option<&mut ElemData> {
        match &mut self.data {
            NodeData::Element(element) => Some(element),
            _ => None,
        }
    }

    pub fn is_element(&self) -> bool {
        matches!(self.data, NodeData::Element(_))
    }

    pub fn is_html(&self, local: &str) -> bool {
        matches!(&self.data, NodeData::Element(element) if element.ns == Ns::Html && element.local == local)
    }
}

#[derive(Debug, Clone)]
pub enum Mutation {
    ChildList {
        target: NodeId,
        added: Vec<NodeId>,
        removed: Vec<NodeId>,
        previous: Option<NodeId>,
        next: Option<NodeId>,
    },
    Attributes {
        target: NodeId,
        name: String,
        old: Option<String>,
    },
    CharacterData {
        target: NodeId,
        old: String,
    },
}

#[derive(Default)]
pub struct Dom {
    pub version: u64,
    pub nodes: Vec<Node>,
    pub mutations: Vec<Mutation>,
    pub inserted: Vec<NodeId>,
    pub removed: Vec<(NodeId, NodeId)>,
}

pub fn element_data(
    ns: Ns,
    local: &str,
    prefix: Option<String>,
    attrs: Vec<Attribute>,
) -> ElemData {
    ElemData {
        ns,
        local: local.to_string(),
        prefix,
        attrs,
        shadow: None,
        template_content: None,
        frame: None,
        style: None,
        attr_nodes: Vec::new(),
        already_started: false,
        parser_inserted: false,
        value: None,
        checked: None,
        sheet: None,
    }
}

impl Dom {
    pub fn add(&mut self, doc: NodeId, data: NodeData) -> NodeId {
        let id = self.nodes.len() as NodeId;
        let doc = if matches!(data, NodeData::Document(_)) {
            id
        } else {
            doc
        };
        self.nodes.push(Node {
            data,
            doc,
            parent: None,
            first_child: None,
            last_child: None,
            prev: None,
            next: None,
            obj: None,
        });
        id
    }

    pub fn node(&self, id: NodeId) -> &Node {
        &self.nodes[id as usize]
    }

    pub fn node_mut(&mut self, id: NodeId) -> &mut Node {
        &mut self.nodes[id as usize]
    }

    pub fn create_document(&mut self, realm: Option<RealmId>, url: &str, is_html: bool) -> NodeId {
        self.add(
            0,
            NodeData::Document(Box::new(DocData {
                realm,
                url: url.to_string(),
                content_type: if is_html {
                    "text/html".into()
                } else {
                    "application/xml".into()
                },
                ready_state: "loading",
                quirks: false,
                current_script: None,
                is_html,
                sheets_dirty: true,
                base_url: None,
            })),
        )
    }

    pub fn doc_data(&self, doc: NodeId) -> &DocData {
        match &self.node(doc).data {
            NodeData::Document(data) => data,
            _ => panic!("node {doc} is not a document"),
        }
    }

    pub fn doc_data_mut(&mut self, doc: NodeId) -> &mut DocData {
        match &mut self.node_mut(doc).data {
            NodeData::Document(data) => data,
            _ => panic!("node {doc} is not a document"),
        }
    }

    pub fn create_element(
        &mut self,
        doc: NodeId,
        ns: Ns,
        local: &str,
        prefix: Option<String>,
        attrs: Vec<Attribute>,
    ) -> NodeId {
        let template = ns == Ns::Html && local == "template";
        let id = self.add(
            doc,
            NodeData::Element(Box::new(element_data(ns, local, prefix, attrs))),
        );
        if template {
            let content = self.add(doc, NodeData::Fragment);
            self.node_mut(id).element_mut().unwrap().template_content = Some(content);
        }
        id
    }

    pub fn children(&self, parent: NodeId) -> Vec<NodeId> {
        let mut out = Vec::new();
        let mut child = self.node(parent).first_child;
        while let Some(id) = child {
            out.push(id);
            child = self.node(id).next;
        }
        out
    }

    pub fn element_children(&self, parent: NodeId) -> Vec<NodeId> {
        self.children(parent)
            .into_iter()
            .filter(|id| self.node(*id).is_element())
            .collect()
    }

    pub fn following(&self, node: NodeId, root: NodeId) -> Option<NodeId> {
        if let Some(first) = self.node(node).first_child {
            return Some(first);
        }
        let mut current = node;
        loop {
            if current == root {
                return None;
            }
            if let Some(next) = self.node(current).next {
                return Some(next);
            }
            current = self.node(current).parent?;
        }
    }

    pub fn descendants(&self, root: NodeId) -> Vec<NodeId> {
        let mut out = Vec::new();
        let mut current = self.node(root).first_child;
        while let Some(id) = current {
            out.push(id);
            current = self.following(id, root);
        }
        out
    }

    pub fn shadow_including_inclusive(&self, root: NodeId) -> Vec<NodeId> {
        let mut out = Vec::new();
        let mut stack = vec![root];
        while let Some(node) = stack.pop() {
            out.push(node);
            let mut children = self.children(node);
            if let Some(shadow) = self.node(node).element().and_then(|element| element.shadow) {
                children.insert(0, shadow);
            }
            for child in children.into_iter().rev() {
                stack.push(child);
            }
        }
        out
    }

    pub fn element_descendants(&self, root: NodeId) -> Vec<NodeId> {
        self.descendants(root)
            .into_iter()
            .filter(|id| self.node(*id).is_element())
            .collect()
    }

    pub fn root(&self, node: NodeId) -> NodeId {
        let mut current = node;
        while let Some(parent) = self.node(current).parent {
            current = parent;
        }
        current
    }

    pub fn shadow_including_root(&self, node: NodeId) -> NodeId {
        let mut root = self.root(node);
        while let NodeData::ShadowRoot { host, .. } = self.node(root).data {
            root = self.root(host);
        }
        root
    }

    pub fn is_connected(&self, node: NodeId) -> bool {
        matches!(
            self.node(self.shadow_including_root(node)).data,
            NodeData::Document(_)
        )
    }

    pub fn is_ancestor(&self, ancestor: NodeId, node: NodeId) -> bool {
        let mut current = self.node(node).parent;
        while let Some(id) = current {
            if id == ancestor {
                return true;
            }
            current = self.node(id).parent;
        }
        false
    }

    pub fn is_inclusive_ancestor(&self, ancestor: NodeId, node: NodeId) -> bool {
        ancestor == node || self.is_ancestor(ancestor, node)
    }

    pub fn parent_element(&self, node: NodeId) -> Option<NodeId> {
        self.node(node)
            .parent
            .filter(|parent| self.node(*parent).is_element())
    }

    fn link(&mut self, parent: NodeId, child: NodeId, before: Option<NodeId>) {
        let previous = match before {
            Some(reference) => self.node(reference).prev,
            None => self.node(parent).last_child,
        };
        {
            let node = self.node_mut(child);
            node.parent = Some(parent);
            node.prev = previous;
            node.next = before;
        }
        match previous {
            Some(previous) => self.node_mut(previous).next = Some(child),
            None => self.node_mut(parent).first_child = Some(child),
        }
        match before {
            Some(reference) => self.node_mut(reference).prev = Some(child),
            None => self.node_mut(parent).last_child = Some(child),
        }
    }

    fn unlink(&mut self, child: NodeId) {
        let (parent, previous, next) = {
            let node = self.node(child);
            (node.parent, node.prev, node.next)
        };
        let Some(parent) = parent else { return };
        match previous {
            Some(previous) => self.node_mut(previous).next = next,
            None => self.node_mut(parent).first_child = next,
        }
        match next {
            Some(next) => self.node_mut(next).prev = previous,
            None => self.node_mut(parent).last_child = previous,
        }
        let node = self.node_mut(child);
        node.parent = None;
        node.prev = None;
        node.next = None;
    }

    pub fn set_doc_recursive(&mut self, node: NodeId, doc: NodeId) {
        if self.node(node).doc == doc {
            return;
        }
        self.node_mut(node).doc = doc;
        let mut stack = self.children(node);
        if let Some(element) = self.node(node).element()
            && let Some(shadow) = element.shadow
        {
            stack.push(shadow);
        }
        while let Some(id) = stack.pop() {
            self.node_mut(id).doc = doc;
            stack.extend(self.children(id));
            if let Some(element) = self.node(id).element()
                && let Some(shadow) = element.shadow
            {
                stack.push(shadow);
            }
        }
    }

    pub fn insert(&mut self, parent: NodeId, child: NodeId, before: Option<NodeId>) {
        let nodes = if matches!(self.node(child).data, NodeData::Fragment) {
            let nodes = self.children(child);
            for node in &nodes {
                self.unlink(*node);
            }
            if !nodes.is_empty() {
                self.mutations.push(Mutation::ChildList {
                    target: child,
                    added: Vec::new(),
                    removed: nodes.clone(),
                    previous: None,
                    next: None,
                });
            }
            nodes
        } else {
            if let Some(old_parent) = self.node(child).parent {
                self.remove(old_parent, child);
            }
            vec![child]
        };
        let doc = self.node(parent).doc;
        let previous = match before {
            Some(reference) => self.node(reference).prev,
            None => self.node(parent).last_child,
        };
        for node in &nodes {
            self.set_doc_recursive(*node, doc);
            self.link(parent, *node, before);
        }
        self.version += 1;
        if !nodes.is_empty() {
            self.mutations.push(Mutation::ChildList {
                target: parent,
                added: nodes.clone(),
                removed: Vec::new(),
                previous,
                next: before,
            });
            self.inserted.extend(nodes);
        }
    }

    pub fn remove(&mut self, parent: NodeId, child: NodeId) {
        let previous = self.node(child).prev;
        let next = self.node(child).next;
        self.unlink(child);
        self.version += 1;
        self.mutations.push(Mutation::ChildList {
            target: parent,
            added: Vec::new(),
            removed: vec![child],
            previous,
            next,
        });
        self.removed.push((parent, child));
    }

    pub fn remove_all_children(&mut self, parent: NodeId) {
        for child in self.children(parent) {
            self.remove(parent, child);
        }
    }

    pub fn text(&self, node: NodeId) -> Option<&str> {
        match &self.node(node).data {
            NodeData::Text(text) | NodeData::Comment(text) => Some(text),
            NodeData::ProcessingInstruction { data, .. } => Some(data),
            NodeData::Attr { value, .. } => Some(value),
            _ => None,
        }
    }

    pub fn set_character_data(&mut self, node: NodeId, value: String) {
        let old = match &mut self.node_mut(node).data {
            NodeData::Text(text) | NodeData::Comment(text) => std::mem::replace(text, value),
            NodeData::ProcessingInstruction { data, .. } => std::mem::replace(data, value),
            _ => return,
        };
        self.version += 1;
        self.mutations
            .push(Mutation::CharacterData { target: node, old });
    }

    pub fn text_content(&self, node: NodeId) -> Option<String> {
        match &self.node(node).data {
            NodeData::Document(_) | NodeData::Doctype { .. } => None,
            NodeData::Text(text) | NodeData::Comment(text) => Some(text.clone()),
            NodeData::ProcessingInstruction { data, .. } => Some(data.clone()),
            NodeData::Attr { value, .. } => Some(value.clone()),
            _ => {
                let mut out = String::new();
                for id in self.descendants(node) {
                    if let NodeData::Text(text) = &self.node(id).data {
                        out.push_str(text);
                    }
                }
                Some(out)
            }
        }
    }

    pub fn child_text(&self, node: NodeId) -> String {
        let mut out = String::new();
        for id in self.children(node) {
            if let NodeData::Text(text) = &self.node(id).data {
                out.push_str(text);
            }
        }
        out
    }

    pub fn attr(&self, node: NodeId, name: &str) -> Option<&str> {
        let element = self.node(node).element()?;
        element
            .attrs
            .iter()
            .find(|attr| attr.qualified() == name)
            .map(|attr| attr.value.as_str())
    }

    pub fn attr_ns(&self, node: NodeId, ns: Option<&str>, local: &str) -> Option<&str> {
        let element = self.node(node).element()?;
        element
            .attrs
            .iter()
            .find(|attr| attr.ns.as_deref() == ns && attr.local == local)
            .map(|attr| attr.value.as_str())
    }

    pub fn set_attr(&mut self, node: NodeId, name: &str, value: &str) {
        let old = {
            let Some(element) = self.node_mut(node).element_mut() else {
                return;
            };
            match element
                .attrs
                .iter_mut()
                .find(|attr| attr.qualified() == name)
            {
                Some(attr) => Some(std::mem::replace(&mut attr.value, value.to_string())),
                None => {
                    element.attrs.push(Attribute {
                        ns: None,
                        prefix: None,
                        local: name.to_string(),
                        value: value.to_string(),
                    });
                    None
                }
            }
        };
        self.version += 1;
        self.mutations.push(Mutation::Attributes {
            target: node,
            name: name.to_string(),
            old,
        });
    }

    pub fn set_attr_ns(
        &mut self,
        node: NodeId,
        ns: Option<String>,
        prefix: Option<String>,
        local: &str,
        value: &str,
    ) {
        let old = {
            let Some(element) = self.node_mut(node).element_mut() else {
                return;
            };
            match element
                .attrs
                .iter_mut()
                .find(|attr| attr.ns == ns && attr.local == local)
            {
                Some(attr) => Some(std::mem::replace(&mut attr.value, value.to_string())),
                None => {
                    element.attrs.push(Attribute {
                        ns,
                        prefix,
                        local: local.to_string(),
                        value: value.to_string(),
                    });
                    None
                }
            }
        };
        self.mutations.push(Mutation::Attributes {
            target: node,
            name: local.to_string(),
            old,
        });
    }

    pub fn remove_attr(&mut self, node: NodeId, name: &str) -> bool {
        let old = {
            let Some(element) = self.node_mut(node).element_mut() else {
                return false;
            };
            let Some(index) = element
                .attrs
                .iter()
                .position(|attr| attr.qualified() == name)
            else {
                return false;
            };
            element.attrs.remove(index).value
        };
        self.mutations.push(Mutation::Attributes {
            target: node,
            name: name.to_string(),
            old: Some(old),
        });
        true
    }

    pub fn local_name(&self, node: NodeId) -> &str {
        self.node(node)
            .element()
            .map(|element| element.local.as_str())
            .unwrap_or("")
    }

    pub fn qualified_name(&self, node: NodeId) -> String {
        match self.node(node).element() {
            Some(element) => match &element.prefix {
                Some(prefix) => format!("{prefix}:{}", element.local),
                None => element.local.clone(),
            },
            None => String::new(),
        }
    }

    pub fn tag_name(&self, node: NodeId) -> String {
        let qualified = self.qualified_name(node);
        let element = self.node(node).element().unwrap();
        let doc = self.node(node).doc;
        if element.ns == Ns::Html && self.doc_data(doc).is_html {
            qualified.to_ascii_uppercase()
        } else {
            qualified
        }
    }

    pub fn get_element_by_id(&self, root: NodeId, id: &str) -> Option<NodeId> {
        if id.is_empty() {
            return None;
        }
        let mut current = self.node(root).first_child;
        while let Some(node) = current {
            if self.attr(node, "id") == Some(id) {
                return Some(node);
            }
            current = self.following(node, root);
        }
        None
    }

    pub fn document_element(&self, doc: NodeId) -> Option<NodeId> {
        self.children(doc)
            .into_iter()
            .find(|id| self.node(*id).is_element())
    }

    pub fn find_child_html(&self, parent: NodeId, local: &str) -> Option<NodeId> {
        self.children(parent)
            .into_iter()
            .find(|id| self.node(*id).is_html(local))
    }

    pub fn body(&self, doc: NodeId) -> Option<NodeId> {
        let html = self.document_element(doc)?;
        self.children(html)
            .into_iter()
            .find(|id| self.node(*id).is_html("body") || self.node(*id).is_html("frameset"))
    }

    pub fn head(&self, doc: NodeId) -> Option<NodeId> {
        let html = self.document_element(doc)?;
        self.find_child_html(html, "head")
    }

    pub fn class_names(&self, node: NodeId) -> Vec<String> {
        self.attr(node, "class")
            .map(|value| value.split_ascii_whitespace().map(str::to_string).collect())
            .unwrap_or_default()
    }

    pub fn compare_position(&self, reference: NodeId, other: NodeId) -> u16 {
        if reference == other {
            return 0;
        }
        if self.shadow_including_root(reference) != self.shadow_including_root(other)
            && self.root(reference) != self.root(other)
        {
            return 1 | 32 | if reference < other { 4 } else { 2 };
        }
        if self.is_ancestor(other, reference) {
            return 8 | 2;
        }
        if self.is_ancestor(reference, other) {
            return 16 | 4;
        }
        let root = self.root(reference);
        let mut current = Some(root);
        while let Some(id) = current {
            if id == other {
                return 2;
            }
            if id == reference {
                return 4;
            }
            current = self.following(id, root);
        }
        1 | 32
    }
}
