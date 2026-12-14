use super::util::*;
use crate::bindings::{Kind, Res, Throw};
use crate::dom::{Attribute, Dom, NodeData, NodeId, Ns};
use crate::h;
use crate::host::{self, dom, dom_mut, with};
use crate::impls::Entry;

pub fn html_interface(local: &str) -> &'static str {
    match local {
        "a" => "HTMLAnchorElement",
        "area" => "HTMLAreaElement",
        "audio" => "HTMLAudioElement",
        "base" => "HTMLBaseElement",
        "body" => "HTMLBodyElement",
        "br" => "HTMLBRElement",
        "button" => "HTMLButtonElement",
        "canvas" => "HTMLCanvasElement",
        "data" => "HTMLDataElement",
        "datalist" => "HTMLDataListElement",
        "details" => "HTMLDetailsElement",
        "dialog" => "HTMLDialogElement",
        "dir" => "HTMLDirectoryElement",
        "div" => "HTMLDivElement",
        "dl" => "HTMLDListElement",
        "embed" => "HTMLEmbedElement",
        "fieldset" => "HTMLFieldSetElement",
        "font" => "HTMLFontElement",
        "form" => "HTMLFormElement",
        "frame" => "HTMLFrameElement",
        "frameset" => "HTMLFrameSetElement",
        "h1" | "h2" | "h3" | "h4" | "h5" | "h6" => "HTMLHeadingElement",
        "head" => "HTMLHeadElement",
        "hr" => "HTMLHRElement",
        "html" => "HTMLHtmlElement",
        "iframe" => "HTMLIFrameElement",
        "img" => "HTMLImageElement",
        "input" => "HTMLInputElement",
        "label" => "HTMLLabelElement",
        "legend" => "HTMLLegendElement",
        "li" => "HTMLLIElement",
        "link" => "HTMLLinkElement",
        "map" => "HTMLMapElement",
        "marquee" => "HTMLMarqueeElement",
        "menu" => "HTMLMenuElement",
        "meta" => "HTMLMetaElement",
        "meter" => "HTMLMeterElement",
        "del" | "ins" => "HTMLModElement",
        "object" => "HTMLObjectElement",
        "ol" => "HTMLOListElement",
        "optgroup" => "HTMLOptGroupElement",
        "option" => "HTMLOptionElement",
        "output" => "HTMLOutputElement",
        "p" => "HTMLParagraphElement",
        "param" => "HTMLParamElement",
        "picture" => "HTMLPictureElement",
        "pre" | "listing" | "xmp" => "HTMLPreElement",
        "progress" => "HTMLProgressElement",
        "q" | "blockquote" => "HTMLQuoteElement",
        "script" => "HTMLScriptElement",
        "select" => "HTMLSelectElement",
        "slot" => "HTMLSlotElement",
        "source" => "HTMLSourceElement",
        "span" => "HTMLSpanElement",
        "style" => "HTMLStyleElement",
        "caption" => "HTMLTableCaptionElement",
        "td" | "th" => "HTMLTableCellElement",
        "col" | "colgroup" => "HTMLTableColElement",
        "table" => "HTMLTableElement",
        "tr" => "HTMLTableRowElement",
        "thead" | "tbody" | "tfoot" => "HTMLTableSectionElement",
        "template" => "HTMLTemplateElement",
        "textarea" => "HTMLTextAreaElement",
        "time" => "HTMLTimeElement",
        "title" => "HTMLTitleElement",
        "track" => "HTMLTrackElement",
        "ul" => "HTMLUListElement",
        "video" => "HTMLVideoElement",
        "abbr" | "acronym" | "address" | "article" | "aside" | "b" | "basefont" | "bdi" | "bdo"
        | "big" | "center" | "cite" | "code" | "dd" | "dfn" | "dt" | "em" | "figcaption"
        | "figure" | "footer" | "header" | "hgroup" | "i" | "kbd" | "main" | "mark" | "nav"
        | "nobr" | "noembed" | "noframes" | "noscript" | "plaintext" | "rb" | "rp" | "rt"
        | "rtc" | "ruby" | "s" | "samp" | "search" | "section" | "small" | "strike" | "strong"
        | "sub" | "summary" | "sup" | "tt" | "u" | "var" | "wbr" => "HTMLElement",
        other if other.contains('-') => "HTMLElement",
        _ => "HTMLUnknownElement",
    }
}

pub fn svg_interface(local: &str) -> &'static str {
    match local {
        "svg" => "SVGSVGElement",
        "g" => "SVGGElement",
        "path" => "SVGPathElement",
        "rect" => "SVGRectElement",
        "circle" => "SVGCircleElement",
        "ellipse" => "SVGEllipseElement",
        "line" => "SVGLineElement",
        "polyline" => "SVGPolylineElement",
        "polygon" => "SVGPolygonElement",
        "text" => "SVGTextElement",
        "tspan" => "SVGTSpanElement",
        "textPath" => "SVGTextPathElement",
        "defs" => "SVGDefsElement",
        "use" => "SVGUseElement",
        "symbol" => "SVGSymbolElement",
        "image" => "SVGImageElement",
        "a" => "SVGAElement",
        "title" => "SVGTitleElement",
        "desc" => "SVGDescElement",
        "style" => "SVGStyleElement",
        "script" => "SVGScriptElement",
        "linearGradient" => "SVGLinearGradientElement",
        "radialGradient" => "SVGRadialGradientElement",
        "stop" => "SVGStopElement",
        "clipPath" => "SVGClipPathElement",
        "mask" => "SVGMaskElement",
        "pattern" => "SVGPatternElement",
        "filter" => "SVGFilterElement",
        "foreignObject" => "SVGForeignObjectElement",
        "marker" => "SVGMarkerElement",
        "metadata" => "SVGMetadataElement",
        "switch" => "SVGSwitchElement",
        "view" => "SVGViewElement",
        "feGaussianBlur" => "SVGFEGaussianBlurElement",
        "feColorMatrix" => "SVGFEColorMatrixElement",
        "feOffset" => "SVGFEOffsetElement",
        "feBlend" => "SVGFEBlendElement",
        "feFlood" => "SVGFEFloodElement",
        "feComposite" => "SVGFECompositeElement",
        "feTurbulence" => "SVGFETurbulenceElement",
        "feMerge" => "SVGFEMergeElement",
        "feMergeNode" => "SVGFEMergeNodeElement",
        "animate" => "SVGAnimateElement",
        "set" => "SVGSetElement",
        _ => "SVGElement",
    }
}

pub fn interface_for(dom: &Dom, node: NodeId) -> &'static str {
    match &dom.node(node).data {
        NodeData::Document(data) => {
            if data.is_html {
                "HTMLDocument"
            } else {
                "XMLDocument"
            }
        }
        NodeData::Doctype { .. } => "DocumentType",
        NodeData::Element(element) => match element.ns {
            Ns::Html => html_interface(&element.local),
            Ns::Svg => svg_interface(&element.local),
            Ns::MathMl => "MathMLElement",
            Ns::None => "Element",
        },
        NodeData::Text(_) => "Text",
        NodeData::Comment(_) => "Comment",
        NodeData::ProcessingInstruction { .. } => "ProcessingInstruction",
        NodeData::Fragment => "DocumentFragment",
        NodeData::ShadowRoot { .. } => "ShadowRoot",
        NodeData::Attr { .. } => "Attr",
    }
}

fn hierarchy_error(method: &str, iface: &str, message: &str) -> Throw {
    Throw::Dom(
        "HierarchyRequestError",
        format!("Failed to execute '{method}' on '{iface}': {message}"),
    )
}

fn check_insert(parent: NodeId, child: NodeId, method: &str) -> Res {
    dom(|dom| {
        let parent_type = dom.node(parent).node_type();
        if !matches!(parent_type, 1 | 9 | 11) {
            return Err(hierarchy_error(
                method,
                "Node",
                "This node type does not support this method.",
            ));
        }
        if dom.is_inclusive_ancestor(child, parent) {
            return Err(hierarchy_error(
                method,
                "Node",
                "The new child element contains the parent.",
            ));
        }
        let child_type = dom.node(child).node_type();
        if matches!(child_type, 9) {
            return Err(hierarchy_error(
                method,
                "Node",
                "Nodes of type '#document' may not be inserted inside nodes of type '#document'.",
            ));
        }
        if parent_type == 9 && child_type == 3 {
            return Err(hierarchy_error(
                method,
                "Node",
                "Nodes of type '#text' may not be inserted inside nodes of type '#document'.",
            ));
        }
        Ok(())
    })
}

pub fn insert_node<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    parent: NodeId,
    child: NodeId,
    before: Option<NodeId>,
) {
    let parent = dom(|dom| {
        match dom
            .node(parent)
            .element()
            .and_then(|element| element.template_content)
        {
            Some(content) if false => content,
            _ => parent,
        }
    });
    dom_mut(|dom| dom.insert(parent, child, before));
    run_insertion_steps(scope);
}

pub fn remove_node<'s>(scope: &mut v8::PinScope<'s, '_>, node: NodeId) {
    let parent = dom(|dom| dom.node(node).parent);
    if let Some(parent) = parent {
        dom_mut(|dom| dom.remove(parent, node));
    }
    run_insertion_steps(scope);
}

pub fn run_insertion_steps<'s>(scope: &mut v8::PinScope<'s, '_>) {
    loop {
        let (inserted, removed) = with(|host| {
            (
                std::mem::take(&mut host.dom.inserted),
                std::mem::take(&mut host.dom.removed),
            )
        });
        crate::impls::mutation::collect(scope);
        if inserted.is_empty() && removed.is_empty() {
            break;
        }
        for (_, node) in removed {
            let frames: Vec<NodeId> = dom(|dom| {
                dom.shadow_including_inclusive(node)
                    .into_iter()
                    .filter(|id| dom.node(*id).is_html("iframe"))
                    .collect()
            });
            for frame in frames {
                crate::impls::frames::frame_removed(scope, frame);
            }
            with(|host| {
                let doc = host.dom.node(node).doc;
                if let NodeData::Document(data) = &mut host.dom.node_mut(doc).data {
                    data.sheets_dirty = true;
                }
            });
        }
        for node in inserted {
            let (connected, targets) = dom(|dom| {
                let connected = dom.is_connected(node);
                let all = dom.shadow_including_inclusive(node);
                let targets: Vec<(NodeId, String)> = all
                    .into_iter()
                    .filter_map(|id| {
                        dom.node(id)
                            .element()
                            .filter(|element| element.ns == Ns::Html)
                            .map(|element| (id, element.local.clone()))
                    })
                    .collect();
                (connected, targets)
            });
            if !connected {
                continue;
            }
            for (id, local) in targets {
                match local.as_str() {
                    "script" => crate::impls::scripts::script_connected(scope, id),
                    "iframe" => crate::impls::frames::frame_connected(scope, id),
                    "style" | "link" => with(|host| {
                        let doc = host.dom.node(id).doc;
                        if let NodeData::Document(data) = &mut host.dom.node_mut(doc).data {
                            data.sheets_dirty = true;
                        }
                    }),
                    _ => {}
                }
            }
        }
    }
}

fn node_name(dom: &Dom, node: NodeId) -> String {
    match &dom.node(node).data {
        NodeData::Element(_) => dom.tag_name(node),
        NodeData::Text(_) => "#text".into(),
        NodeData::Comment(_) => "#comment".into(),
        NodeData::Document(_) => "#document".into(),
        NodeData::Doctype { name, .. } => name.clone(),
        NodeData::Fragment | NodeData::ShadowRoot { .. } => "#document-fragment".into(),
        NodeData::ProcessingInstruction { target, .. } => target.clone(),
        NodeData::Attr { prefix, local, .. } => match prefix {
            Some(prefix) => format!("{prefix}:{local}"),
            None => local.clone(),
        },
    }
}

h!(node_type(scope, args, rv) {
  let node = host::this_node(scope, args)?;
  rv.set_uint32(dom(|dom| dom.node(node).node_type()) as u32);
  Ok(())
});

h!(get_node_name(scope, args, rv) {
  let node = host::this_node(scope, args)?;
  let name = dom(|dom| node_name(dom, node));
  set_str(scope, rv, &name)
});

h!(base_uri(scope, args, rv) {
  let node = host::this_node(scope, args)?;
  let url = dom(|dom| {
    let data = dom.doc_data(dom.node(node).doc);
    data.base_url.clone().unwrap_or_else(|| data.url.clone())
  });
  set_str(scope, rv, &url)
});

h!(is_connected(scope, args, rv) {
  let node = host::this_node(scope, args)?;
  rv.set_bool(dom(|dom| dom.is_connected(node)));
  Ok(())
});

h!(owner_document(scope, args, rv) {
  let node = host::this_node(scope, args)?;
  let doc = dom(|dom| if matches!(dom.node(node).data, NodeData::Document(_)) { None } else { Some(dom.node(node).doc) });
  set_node(scope, rv, doc)
});

h!(parent_node(scope, args, rv) {
  let node = host::this_node(scope, args)?;
  let parent = dom(|dom| dom.node(node).parent);
  set_node(scope, rv, parent)
});

h!(parent_element(scope, args, rv) {
  let node = host::this_node(scope, args)?;
  let parent = dom(|dom| dom.parent_element(node));
  set_node(scope, rv, parent)
});

h!(first_child(scope, args, rv) {
  let node = host::this_node(scope, args)?;
  let child = dom(|dom| dom.node(node).first_child);
  set_node(scope, rv, child)
});

h!(last_child(scope, args, rv) {
  let node = host::this_node(scope, args)?;
  let child = dom(|dom| dom.node(node).last_child);
  set_node(scope, rv, child)
});

h!(previous_sibling(scope, args, rv) {
  let node = host::this_node(scope, args)?;
  let sibling = dom(|dom| dom.node(node).prev);
  set_node(scope, rv, sibling)
});

h!(next_sibling(scope, args, rv) {
  let node = host::this_node(scope, args)?;
  let sibling = dom(|dom| dom.node(node).next);
  set_node(scope, rv, sibling)
});

h!(child_nodes(scope, args, rv) {
  let node = host::this_node(scope, args)?;
  let list = crate::impls::collections::child_nodes(scope, node);
  rv.set(list.into());
  Ok(())
});

h!(has_child_nodes(scope, args, rv) {
  let node = host::this_node(scope, args)?;
  rv.set_bool(dom(|dom| dom.node(node).first_child.is_some()));
  Ok(())
});

h!(get_node_value(scope, args, rv) {
  let node = host::this_node(scope, args)?;
  let value = dom(|dom| dom.text(node).map(str::to_string));
  set_opt_str(scope, rv, value.as_deref())
});

h!(set_node_value(scope, args, rv) {
  let node = host::this_node(scope, args)?;
  let value = if args.get(0).is_null() { String::new() } else { arg_string(scope, args, 0)? };
  set_data(scope, node, value);
  Ok(())
});

pub fn set_data<'s>(scope: &mut v8::PinScope<'s, '_>, node: NodeId, value: String) {
    let is_attr = dom(|dom| matches!(dom.node(node).data, NodeData::Attr { .. }));
    if is_attr {
        let owner = dom_mut(|dom| match &mut dom.node_mut(node).data {
            NodeData::Attr {
                value: current,
                owner,
                local,
                ..
            } => {
                *current = value.clone();
                owner.map(|owner| (owner, local.clone()))
            }
            _ => None,
        });
        if let Some((owner, name)) = owner {
            dom_mut(|dom| dom.set_attr(owner, &name, &value));
        }
    } else {
        dom_mut(|dom| dom.set_character_data(node, value));
    }
    crate::impls::mutation::collect(scope);
}

h!(get_text_content(scope, args, rv) {
  let node = host::this_node(scope, args)?;
  let text = dom(|dom| dom.text_content(node));
  set_opt_str(scope, rv, text.as_deref())
});

pub fn replace_all_with_text<'s>(scope: &mut v8::PinScope<'s, '_>, node: NodeId, text: &str) {
    dom_mut(|dom| {
        dom.remove_all_children(node);
        if !text.is_empty() {
            let doc = dom.node(node).doc;
            let child = dom.add(doc, NodeData::Text(text.to_string()));
            dom.insert(node, child, None);
        }
    });
    run_insertion_steps(scope);
}

h!(set_text_content(scope, args, rv) {
  let node = host::this_node(scope, args)?;
  let text = if args.get(0).is_null() { String::new() } else { arg_string(scope, args, 0)? };
  let kind = dom(|dom| dom.node(node).node_type());
  match kind {
    1 | 11 => replace_all_with_text(scope, node, &text),
    2 | 3 | 7 | 8 => set_data(scope, node, text),
    _ => {}
  }
  Ok(())
});

h!(get_root_node(scope, args, rv) {
  let node = host::this_node(scope, args)?;
  let composed = dict_bool(scope, args.get(0), "composed").unwrap_or(false);
  let root = dom(|dom| if composed { dom.shadow_including_root(node) } else { dom.root(node) });
  set_node(scope, rv, Some(root))
});

h!(contains(scope, args, rv) {
  let node = host::this_node(scope, args)?;
  let other = host::value_node(scope, args.get(0));
  rv.set_bool(other.map(|other| dom(|dom| dom.is_inclusive_ancestor(node, other))).unwrap_or(false));
  Ok(())
});

h!(compare_document_position(scope, args, rv) {
  let node = host::this_node(scope, args)?;
  need(args, 1, "compareDocumentPosition", "Node")?;
  let other = arg_node(scope, args, 0, "compareDocumentPosition", "Node")?;
  rv.set_uint32(dom(|dom| dom.compare_position(node, other)) as u32);
  Ok(())
});

h!(is_same_node(scope, args, rv) {
  let node = host::this_node(scope, args)?;
  rv.set_bool(host::value_node(scope, args.get(0)) == Some(node));
  Ok(())
});

h!(is_equal_node(scope, args, rv) {
  let node = host::this_node(scope, args)?;
  let other = host::value_node(scope, args.get(0));
  let equal = other.map(|other| crate::html::outer_html(node) == crate::html::outer_html(other) && dom(|dom| dom.node(node).node_type() == dom.node(other).node_type())).unwrap_or(false);
  rv.set_bool(equal);
  Ok(())
});

h!(append_child(scope, args, rv) {
  let parent = host::this_node(scope, args)?;
  need(args, 1, "appendChild", "Node")?;
  let child = arg_node(scope, args, 0, "appendChild", "Node")?;
  check_insert(parent, child, "appendChild")?;
  insert_node(scope, parent, child, None);
  rv.set(args.get(0));
  Ok(())
});

h!(insert_before(scope, args, rv) {
  let parent = host::this_node(scope, args)?;
  need(args, 2, "insertBefore", "Node")?;
  let child = arg_node(scope, args, 0, "insertBefore", "Node")?;
  let reference = arg_opt_node(scope, args, 1, "insertBefore", "Node")?;
  if let Some(reference) = reference
    && dom(|dom| dom.node(reference).parent) != Some(parent) {
      return Err(Throw::Dom("NotFoundError", "Failed to execute 'insertBefore' on 'Node': The node before which the new node is to be inserted is not a child of this node.".into()));
    }
  check_insert(parent, child, "insertBefore")?;
  let reference = if reference == Some(child) { dom(|dom| dom.node(child).next) } else { reference };
  insert_node(scope, parent, child, reference);
  rv.set(args.get(0));
  Ok(())
});

h!(remove_child(scope, args, rv) {
  let parent = host::this_node(scope, args)?;
  need(args, 1, "removeChild", "Node")?;
  let child = arg_node(scope, args, 0, "removeChild", "Node")?;
  if dom(|dom| dom.node(child).parent) != Some(parent) {
    return Err(Throw::Dom("NotFoundError", "Failed to execute 'removeChild' on 'Node': The node to be removed is not a child of this node.".into()));
  }
  remove_node(scope, child);
  rv.set(args.get(0));
  Ok(())
});

h!(replace_child(scope, args, rv) {
  let parent = host::this_node(scope, args)?;
  need(args, 2, "replaceChild", "Node")?;
  let child = arg_node(scope, args, 0, "replaceChild", "Node")?;
  let old = arg_node(scope, args, 1, "replaceChild", "Node")?;
  if dom(|dom| dom.node(old).parent) != Some(parent) {
    return Err(Throw::Dom("NotFoundError", "Failed to execute 'replaceChild' on 'Node': The node to be replaced is not a child of this node.".into()));
  }
  check_insert(parent, child, "replaceChild")?;
  if child != old {
    let next = dom(|dom| dom.node(old).next);
    let next = if next == Some(child) { dom(|dom| dom.node(child).next) } else { next };
    dom_mut(|dom| dom.remove(parent, old));
    insert_node(scope, parent, child, next);
  }
  rv.set(args.get(1));
  Ok(())
});

pub fn clone_node(dom: &mut Dom, node: NodeId, doc: NodeId, deep: bool) -> NodeId {
    let data = match &dom.node(node).data {
        NodeData::Element(element) => {
            let mut copy = crate::dom::element_data(
                element.ns,
                &element.local,
                element.prefix.clone(),
                element.attrs.clone(),
            );
            copy.value = element.value.clone();
            copy.checked = element.checked;
            copy.already_started = element.already_started;
            NodeData::Element(Box::new(copy))
        }
        NodeData::Text(text) => NodeData::Text(text.clone()),
        NodeData::Comment(text) => NodeData::Comment(text.clone()),
        NodeData::ProcessingInstruction { target, data } => NodeData::ProcessingInstruction {
            target: target.clone(),
            data: data.clone(),
        },
        NodeData::Doctype {
            name,
            public_id,
            system_id,
        } => NodeData::Doctype {
            name: name.clone(),
            public_id: public_id.clone(),
            system_id: system_id.clone(),
        },
        NodeData::Fragment | NodeData::ShadowRoot { .. } => NodeData::Fragment,
        NodeData::Attr {
            ns,
            prefix,
            local,
            value,
            ..
        } => NodeData::Attr {
            owner: None,
            ns: ns.clone(),
            prefix: prefix.clone(),
            local: local.clone(),
            value: value.clone(),
        },
        NodeData::Document(data) => {
            let url = data.url.clone();
            let is_html = data.is_html;
            let copy = dom.create_document(None, &url, is_html);
            if deep {
                for child in dom.children(node) {
                    let child_copy = clone_node(dom, child, copy, true);
                    dom.insert(copy, child_copy, None);
                }
            }
            return copy;
        }
    };
    let is_template = matches!(&data, NodeData::Element(element) if element.ns == Ns::Html && element.local == "template");
    let copy = dom.add(doc, data);
    if is_template {
        let content = dom.add(doc, NodeData::Fragment);
        dom.node_mut(copy).element_mut().unwrap().template_content = Some(content);
        if deep
            && let Some(source) = dom
                .node(node)
                .element()
                .and_then(|element| element.template_content)
        {
            for child in dom.children(source) {
                let child_copy = clone_node(dom, child, doc, true);
                dom.insert(content, child_copy, None);
            }
        }
    }
    if deep {
        for child in dom.children(node) {
            let child_copy = clone_node(dom, child, doc, true);
            dom.insert(copy, child_copy, None);
        }
    }
    copy
}

h!(clone_node_method(scope, args, rv) {
  let node = host::this_node(scope, args)?;
  let deep = arg_bool(scope, args, 0);
  let copy = dom_mut(|dom| {
    let doc = dom.node(node).doc;
    let copy = clone_node(dom, node, doc, deep);
    dom.inserted.clear();
    dom.mutations.retain(|mutation| !matches!(mutation, crate::dom::Mutation::ChildList { .. }));
    copy
  });
  set_node(scope, rv, Some(copy))
});

h!(normalize(scope, args, rv) {
  let node = host::this_node(scope, args)?;
  dom_mut(|dom| {
    for id in dom.descendants(node) {
      if !matches!(dom.node(id).data, NodeData::Text(_)) || dom.node(id).parent.is_none() {
        continue;
      }
      let empty = matches!(&dom.node(id).data, NodeData::Text(text) if text.is_empty());
      if empty {
        let parent = dom.node(id).parent.unwrap();
        dom.remove(parent, id);
        continue;
      }
      while let Some(next) = dom.node(id).next {
        let NodeData::Text(more) = &dom.node(next).data else { break };
        let more = more.clone();
        if let NodeData::Text(text) = &mut dom.node_mut(id).data {
          text.push_str(&more);
        }
        let parent = dom.node(next).parent.unwrap();
        dom.remove(parent, next);
      }
    }
  });
  run_insertion_steps(scope);
  Ok(())
});

h!(lookup_namespace_uri(scope, args, rv) {
  let node = host::this_node(scope, args)?;
  let prefix = arg_opt_string(scope, args, 0)?;
  let uri = dom(|dom| {
    let element = if dom.node(node).is_element() { Some(node) } else { dom.parent_element(node) };
    let element = element?;
    let data = dom.node(element).element()?;
    if prefix.is_none() { data.ns.uri().map(str::to_string) } else { None }
  });
  set_opt_str(scope, rv, uri.as_deref())
});

h!(namespace_uri(scope, args, rv) {
  let node = host::this_node(scope, args)?;
  let uri = dom(|dom| match &dom.node(node).data {
    NodeData::Element(element) => element.ns.uri().map(str::to_string),
    NodeData::Attr { ns, .. } => ns.clone(),
    _ => None,
  });
  set_opt_str(scope, rv, uri.as_deref())
});

h!(prefix(scope, args, rv) {
  let node = host::this_node(scope, args)?;
  let prefix = dom(|dom| match &dom.node(node).data {
    NodeData::Element(element) => element.prefix.clone(),
    NodeData::Attr { prefix, .. } => prefix.clone(),
    _ => None,
  });
  set_opt_str(scope, rv, prefix.as_deref())
});

h!(local_name(scope, args, rv) {
  let node = host::this_node(scope, args)?;
  let name = dom(|dom| match &dom.node(node).data {
    NodeData::Element(element) => element.local.clone(),
    NodeData::Attr { local, .. } => local.clone(),
    _ => String::new(),
  });
  set_str(scope, rv, &name)
});

h!(tag_name(scope, args, rv) {
  let node = host::this_node(scope, args)?;
  let name = dom(|dom| dom.tag_name(node));
  set_str(scope, rv, &name)
});

fn html_lower(dom: &Dom, node: NodeId, name: &str) -> String {
    let element = dom.node(node).element();
    let is_html = element
        .map(|element| element.ns == Ns::Html)
        .unwrap_or(false)
        && dom.doc_data(dom.node(node).doc).is_html;
    if is_html {
        name.to_ascii_lowercase()
    } else {
        name.to_string()
    }
}

h!(get_attribute(scope, args, rv) {
  let node = host::this_node(scope, args)?;
  need(args, 1, "getAttribute", "Element")?;
  let name = arg_string(scope, args, 0)?;
  let value = dom(|dom| {
    let name = html_lower(dom, node, &name);
    dom.attr(node, &name).map(str::to_string)
  });
  set_opt_str(scope, rv, value.as_deref())
});

h!(get_attribute_ns(scope, args, rv) {
  let node = host::this_node(scope, args)?;
  need(args, 2, "getAttributeNS", "Element")?;
  let ns = arg_opt_string(scope, args, 0)?.filter(|ns| !ns.is_empty());
  let local = arg_string(scope, args, 1)?;
  let value = dom(|dom| dom.attr_ns(node, ns.as_deref(), &local).map(str::to_string));
  set_opt_str(scope, rv, value.as_deref())
});

fn valid_name(name: &str) -> bool {
    let mut chars = name.chars();
    match chars.next() {
        Some(first)
            if first.is_alphabetic() || first == '_' || first == ':' || (first as u32) > 0x7f => {}
        _ => return false,
    }
    chars.all(|character| {
        character.is_alphanumeric()
            || matches!(character, '_' | ':' | '-' | '.')
            || (character as u32) > 0x7f
    })
}

pub fn set_attribute_now<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    node: NodeId,
    name: &str,
    value: &str,
) {
    dom_mut(|dom| dom.set_attr(node, name, value));
    attribute_changed(scope, node, name);
}

pub fn attribute_changed<'s>(scope: &mut v8::PinScope<'s, '_>, node: NodeId, name: &str) {
    let (local, connected) = dom(|dom| (dom.local_name(node).to_string(), dom.is_connected(node)));
    match (local.as_str(), name) {
        ("script", "src") if connected => crate::impls::scripts::script_connected(scope, node),
        ("iframe", "src") | ("iframe", "srcdoc") if connected => {
            crate::impls::frames::frame_src_changed(scope, node)
        }
        ("img", "src") => crate::impls::html_elements::image_src_set(scope, node),
        _ => {}
    }
    crate::impls::mutation::collect(scope);
}

h!(set_attribute(scope, args, rv) {
  let node = host::this_node(scope, args)?;
  need(args, 2, "setAttribute", "Element")?;
  let name = arg_string(scope, args, 0)?;
  let value = arg_string(scope, args, 1)?;
  if !valid_name(&name) {
    return Err(Throw::Dom("InvalidCharacterError", format!("Failed to execute 'setAttribute' on 'Element': '{name}' is not a valid attribute name.")));
  }
  let name = dom(|dom| html_lower(dom, node, &name));
  set_attribute_now(scope, node, &name, &value);
  Ok(())
});

h!(set_attribute_ns(scope, args, rv) {
  let node = host::this_node(scope, args)?;
  need(args, 3, "setAttributeNS", "Element")?;
  let ns = arg_opt_string(scope, args, 0)?.filter(|ns| !ns.is_empty());
  let qualified = arg_string(scope, args, 1)?;
  let value = arg_string(scope, args, 2)?;
  let (prefix, local) = match qualified.split_once(':') {
    Some((prefix, local)) => (Some(prefix.to_string()), local.to_string()),
    None => (None, qualified.clone()),
  };
  dom_mut(|dom| dom.set_attr_ns(node, ns, prefix, &local, &value));
  attribute_changed(scope, node, &local);
  Ok(())
});

h!(remove_attribute(scope, args, rv) {
  let node = host::this_node(scope, args)?;
  need(args, 1, "removeAttribute", "Element")?;
  let name = arg_string(scope, args, 0)?;
  dom_mut(|dom| {
    let name = html_lower(dom, node, &name);
    dom.remove_attr(node, &name);
  });
  crate::impls::mutation::collect(scope);
  Ok(())
});

h!(remove_attribute_ns(scope, args, rv) {
  let node = host::this_node(scope, args)?;
  let ns = arg_opt_string(scope, args, 0)?.filter(|ns| !ns.is_empty());
  let local = arg_string(scope, args, 1)?;
  dom_mut(|dom| {
    let name = dom.node(node).element().and_then(|element| element.attrs.iter().find(|attr| attr.ns == ns && attr.local == local).map(Attribute::qualified));
    if let Some(name) = name {
      dom.remove_attr(node, &name);
    }
  });
  crate::impls::mutation::collect(scope);
  Ok(())
});

h!(has_attribute(scope, args, rv) {
  let node = host::this_node(scope, args)?;
  need(args, 1, "hasAttribute", "Element")?;
  let name = arg_string(scope, args, 0)?;
  rv.set_bool(dom(|dom| {
    let name = html_lower(dom, node, &name);
    dom.attr(node, &name).is_some()
  }));
  Ok(())
});

h!(has_attribute_ns(scope, args, rv) {
  let node = host::this_node(scope, args)?;
  let ns = arg_opt_string(scope, args, 0)?.filter(|ns| !ns.is_empty());
  let local = arg_string(scope, args, 1)?;
  rv.set_bool(dom(|dom| dom.attr_ns(node, ns.as_deref(), &local).is_some()));
  Ok(())
});

h!(has_attributes(scope, args, rv) {
  let node = host::this_node(scope, args)?;
  rv.set_bool(dom(|dom| dom.node(node).element().map(|element| !element.attrs.is_empty()).unwrap_or(false)));
  Ok(())
});

h!(toggle_attribute(scope, args, rv) {
  let node = host::this_node(scope, args)?;
  let name = arg_string(scope, args, 0)?;
  let force = if args.length() > 1 { Some(arg_bool(scope, args, 1)) } else { None };
  let name = dom(|dom| html_lower(dom, node, &name));
  let present = dom(|dom| dom.attr(node, &name).is_some());
  let result = match (present, force) {
    (true, Some(true)) => true,
    (true, _) => {
      dom_mut(|dom| dom.remove_attr(node, &name));
      false
    }
    (false, Some(false)) => false,
    (false, _) => {
      set_attribute_now(scope, node, &name, "");
      true
    }
  };
  crate::impls::mutation::collect(scope);
  rv.set_bool(result);
  Ok(())
});

h!(get_attribute_names(scope, args, rv) {
  let node = host::this_node(scope, args)?;
  let names: Vec<String> = dom(|dom| dom.node(node).element().map(|element| element.attrs.iter().map(Attribute::qualified).collect()).unwrap_or_default());
  rv.set(string_array(scope, &names).into());
  Ok(())
});

pub fn attr_node(dom: &mut Dom, owner: NodeId, name: &str) -> Option<NodeId> {
    let attr = dom
        .node(owner)
        .element()?
        .attrs
        .iter()
        .find(|attr| attr.qualified() == name)?
        .clone();
    if let Some(existing) = dom
        .node(owner)
        .element()?
        .attr_nodes
        .iter()
        .find(|(key, _)| key == name)
        .map(|(_, id)| *id)
    {
        if let NodeData::Attr { value, .. } = &mut dom.node_mut(existing).data {
            *value = attr.value.clone();
        }
        return Some(existing);
    }
    let doc = dom.node(owner).doc;
    let id = dom.add(
        doc,
        NodeData::Attr {
            owner: Some(owner),
            ns: attr.ns.clone(),
            prefix: attr.prefix.clone(),
            local: attr.local.clone(),
            value: attr.value.clone(),
        },
    );
    dom.node_mut(owner)
        .element_mut()?
        .attr_nodes
        .push((name.to_string(), id));
    Some(id)
}

h!(get_attribute_node(scope, args, rv) {
  let node = host::this_node(scope, args)?;
  let name = arg_string(scope, args, 0)?;
  let attr = dom_mut(|dom| {
    let name = html_lower(dom, node, &name);
    attr_node(dom, node, &name)
  });
  set_node(scope, rv, attr)
});

h!(attr_name(scope, args, rv) {
  let node = host::this_node(scope, args)?;
  let name = dom(|dom| node_name(dom, node));
  set_str(scope, rv, &name)
});

h!(attr_value(scope, args, rv) {
  let node = host::this_node(scope, args)?;
  let value = dom(|dom| dom.text(node).unwrap_or("").to_string());
  set_str(scope, rv, &value)
});

h!(attr_owner(scope, args, rv) {
  let node = host::this_node(scope, args)?;
  let owner = dom(|dom| match &dom.node(node).data {
    NodeData::Attr { owner, .. } => *owner,
    _ => None,
  });
  set_node(scope, rv, owner)
});

h!(attr_specified(scope, args, rv) {
  rv.set_bool(true);
  Ok(())
});

fn reflect_get(node: NodeId, name: &str) -> String {
    dom(|dom| dom.attr(node, name).unwrap_or("").to_string())
}

h!(get_id(scope, args, rv) {
  let node = host::this_node(scope, args)?;
  set_str(scope, rv, &reflect_get(node, "id"))
});

h!(set_id(scope, args, rv) {
  let node = host::this_node(scope, args)?;
  let value = arg_string(scope, args, 0)?;
  set_attribute_now(scope, node, "id", &value);
  Ok(())
});

h!(get_class_name(scope, args, rv) {
  let node = host::this_node(scope, args)?;
  set_str(scope, rv, &reflect_get(node, "class"))
});

h!(set_class_name(scope, args, rv) {
  let node = host::this_node(scope, args)?;
  let value = arg_string(scope, args, 0)?;
  set_attribute_now(scope, node, "class", &value);
  Ok(())
});

h!(get_slot(scope, args, rv) {
  let node = host::this_node(scope, args)?;
  set_str(scope, rv, &reflect_get(node, "slot"))
});

h!(attributes(scope, args, rv) {
  let node = host::this_node(scope, args)?;
  let map = crate::impls::collections::named_node_map(scope, node);
  rv.set(map.into());
  Ok(())
});

h!(class_list(scope, args, rv) {
  let node = host::this_node(scope, args)?;
  let list = crate::impls::collections::token_list(scope, node, "class");
  rv.set(list.into());
  Ok(())
});

h!(shadow_root(scope, args, rv) {
  let node = host::this_node(scope, args)?;
  let shadow = dom(|dom| dom.node(node).element().and_then(|element| element.shadow).filter(|shadow| matches!(dom.node(*shadow).data, NodeData::ShadowRoot { open: true, .. })));
  set_node(scope, rv, shadow)
});

h!(attach_shadow(scope, args, rv) {
  let node = host::this_node(scope, args)?;
  need(args, 1, "attachShadow", "Element")?;
  let mode = dict_string(scope, args.get(0), "mode").ok_or_else(|| Throw::Type("Failed to execute 'attachShadow' on 'Element': Failed to read the 'mode' property from 'ShadowRootInit': Required member is undefined.".into()))?;
  let open = match mode.as_str() {
    "open" => true,
    "closed" => false,
    other => return Err(Throw::Type(format!("Failed to execute 'attachShadow' on 'Element': Failed to read the 'mode' property from 'ShadowRootInit': The provided value '{other}' is not a valid enum value of type ShadowRootMode."))),
  };
  let allowed = dom(|dom| {
    let element = dom.node(node).element().unwrap();
    element.ns == Ns::Html && (matches!(element.local.as_str(), "article" | "aside" | "blockquote" | "body" | "div" | "footer" | "h1" | "h2" | "h3" | "h4" | "h5" | "h6" | "header" | "main" | "nav" | "p" | "section" | "span") || element.local.contains('-'))
  });
  if !allowed {
    return Err(Throw::Dom("NotSupportedError", "Failed to execute 'attachShadow' on 'Element': This element does not support attachShadow".into()));
  }
  if dom(|dom| dom.node(node).element().unwrap().shadow.is_some()) {
    return Err(Throw::Dom("NotSupportedError", "Failed to execute 'attachShadow' on 'Element': Shadow root cannot be created on a host which already hosts a shadow tree.".into()));
  }
  let shadow = dom_mut(|dom| {
    let doc = dom.node(node).doc;
    let shadow = dom.add(doc, NodeData::ShadowRoot { host: node, open });
    dom.node_mut(node).element_mut().unwrap().shadow = Some(shadow);
    shadow
  });
  set_node(scope, rv, Some(shadow))
});

h!(shadow_host(scope, args, rv) {
  let node = host::this_node(scope, args)?;
  let host_node = dom(|dom| match dom.node(node).data {
    NodeData::ShadowRoot { host, .. } => Some(host),
    _ => None,
  });
  set_node(scope, rv, host_node)
});

h!(shadow_mode(scope, args, rv) {
  let node = host::this_node(scope, args)?;
  let open = dom(|dom| matches!(dom.node(node).data, NodeData::ShadowRoot { open: true, .. }));
  set_str(scope, rv, if open { "open" } else { "closed" })
});

h!(children(scope, args, rv) {
  let node = host::this_node(scope, args)?;
  let collection = crate::impls::collections::live_collection(scope, node, crate::impls::collections::Filter::Children);
  rv.set(collection.into());
  Ok(())
});

h!(first_element_child(scope, args, rv) {
  let node = host::this_node(scope, args)?;
  let child = dom(|dom| dom.element_children(node).first().copied());
  set_node(scope, rv, child)
});

h!(last_element_child(scope, args, rv) {
  let node = host::this_node(scope, args)?;
  let child = dom(|dom| dom.element_children(node).last().copied());
  set_node(scope, rv, child)
});

h!(child_element_count(scope, args, rv) {
  let node = host::this_node(scope, args)?;
  rv.set_uint32(dom(|dom| dom.element_children(node).len()) as u32);
  Ok(())
});

h!(previous_element_sibling(scope, args, rv) {
  let node = host::this_node(scope, args)?;
  let sibling = dom(|dom| {
    let mut current = dom.node(node).prev;
    while let Some(id) = current {
      if dom.node(id).is_element() {
        return Some(id);
      }
      current = dom.node(id).prev;
    }
    None
  });
  set_node(scope, rv, sibling)
});

h!(next_element_sibling(scope, args, rv) {
  let node = host::this_node(scope, args)?;
  let sibling = dom(|dom| {
    let mut current = dom.node(node).next;
    while let Some(id) = current {
      if dom.node(id).is_element() {
        return Some(id);
      }
      current = dom.node(id).next;
    }
    None
  });
  set_node(scope, rv, sibling)
});

fn nodes_from_args<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    args: &v8::FunctionCallbackArguments<'s>,
    doc: NodeId,
) -> Result<NodeId, Throw> {
    let mut nodes = Vec::new();
    for index in 0..args.length() {
        let value = args.get(index);
        match host::value_node(scope, value) {
            Some(node) => nodes.push(node),
            None => {
                let text = host::to_string(scope, value)?;
                nodes.push(dom_mut(|dom| dom.add(doc, NodeData::Text(text))));
            }
        }
    }
    Ok(dom_mut(|dom| {
        if nodes.len() == 1 {
            return nodes[0];
        }
        let fragment = dom.add(doc, NodeData::Fragment);
        for node in nodes {
            dom.insert(fragment, node, None);
        }
        dom.mutations.retain(|mutation| !matches!(mutation, crate::dom::Mutation::ChildList { target, .. } if *target == fragment));
        dom.inserted.clear();
        fragment
    }))
}

h!(append(scope, args, rv) {
  let node = host::this_node(scope, args)?;
  let doc = dom(|dom| dom.node(node).doc);
  let child = nodes_from_args(scope, args, doc)?;
  check_insert(node, child, "append")?;
  insert_node(scope, node, child, None);
  Ok(())
});

h!(prepend(scope, args, rv) {
  let node = host::this_node(scope, args)?;
  let doc = dom(|dom| dom.node(node).doc);
  let child = nodes_from_args(scope, args, doc)?;
  check_insert(node, child, "prepend")?;
  let first = dom(|dom| dom.node(node).first_child);
  insert_node(scope, node, child, first);
  Ok(())
});

h!(replace_children(scope, args, rv) {
  let node = host::this_node(scope, args)?;
  let doc = dom(|dom| dom.node(node).doc);
  let child = nodes_from_args(scope, args, doc)?;
  dom_mut(|dom| dom.remove_all_children(node));
  if args.length() > 0 {
    insert_node(scope, node, child, None);
  } else {
    run_insertion_steps(scope);
  }
  Ok(())
});

h!(before(scope, args, rv) {
  let node = host::this_node(scope, args)?;
  let Some(parent) = dom(|dom| dom.node(node).parent) else { return Ok(()) };
  let doc = dom(|dom| dom.node(node).doc);
  let child = nodes_from_args(scope, args, doc)?;
  insert_node(scope, parent, child, Some(node));
  Ok(())
});

h!(after(scope, args, rv) {
  let node = host::this_node(scope, args)?;
  let Some(parent) = dom(|dom| dom.node(node).parent) else { return Ok(()) };
  let doc = dom(|dom| dom.node(node).doc);
  let child = nodes_from_args(scope, args, doc)?;
  let next = dom(|dom| dom.node(node).next);
  insert_node(scope, parent, child, next);
  Ok(())
});

h!(replace_with(scope, args, rv) {
  let node = host::this_node(scope, args)?;
  let Some(parent) = dom(|dom| dom.node(node).parent) else { return Ok(()) };
  let doc = dom(|dom| dom.node(node).doc);
  let child = nodes_from_args(scope, args, doc)?;
  let next = dom(|dom| dom.node(node).next);
  dom_mut(|dom| dom.remove(parent, node));
  insert_node(scope, parent, child, next);
  Ok(())
});

h!(remove(scope, args, rv) {
  let node = host::this_node(scope, args)?;
  remove_node(scope, node);
  Ok(())
});

h!(get_inner_html(scope, args, rv) {
  let node = host::this_node(scope, args)?;
  set_str(scope, rv, &crate::html::inner_html(node))
});

pub fn set_inner_html_now<'s>(scope: &mut v8::PinScope<'s, '_>, node: NodeId, markup: &str) {
    let (doc, local, ns, target) = dom(|dom| {
        let element = dom.node(node).element();
        let target = element
            .and_then(|element| element.template_content)
            .unwrap_or(node);
        (
            dom.node(node).doc,
            element
                .map(|element| element.local.clone())
                .unwrap_or_else(|| "body".into()),
            element.map(|element| element.ns).unwrap_or(Ns::Html),
            target,
        )
    });
    let fragment = crate::html::parse_fragment(doc, &local, ns, markup);
    dom_mut(|dom| dom.remove_all_children(target));
    insert_node(scope, target, fragment, None);
}

h!(set_inner_html(scope, args, rv) {
  let node = host::this_node(scope, args)?;
  let sink = if dom(|dom| matches!(dom.node(node).data, NodeData::ShadowRoot { .. })) { "ShadowRoot innerHTML" } else { "Element innerHTML" };
  let markup = if args.get(0).is_null() { String::new() } else { crate::impls::trusted_types::sink_text(scope, args.get(0), "TrustedHTML", sink, false)? };
  set_inner_html_now(scope, node, &markup);
  Ok(())
});

h!(get_outer_html(scope, args, rv) {
  let node = host::this_node(scope, args)?;
  set_str(scope, rv, &crate::html::outer_html(node))
});

h!(set_outer_html(scope, args, rv) {
  let node = host::this_node(scope, args)?;
  let markup = crate::impls::trusted_types::sink_text(scope, args.get(0), "TrustedHTML", "Element outerHTML", false)?;
  let Some(parent) = dom(|dom| dom.node(node).parent) else { return Ok(()) };
  let doc = dom(|dom| dom.node(node).doc);
  let fragment = crate::html::parse_fragment(doc, "body", Ns::Html, &markup);
  let next = dom(|dom| dom.node(node).next);
  dom_mut(|dom| dom.remove(parent, node));
  insert_node(scope, parent, fragment, next);
  Ok(())
});

h!(insert_adjacent_html(scope, args, rv) {
  let node = host::this_node(scope, args)?;
  need(args, 2, "insertAdjacentHTML", "Element")?;
  let position = arg_string(scope, args, 0)?.to_ascii_lowercase();
  let markup = crate::impls::trusted_types::sink_text(scope, args.get(1), "TrustedHTML", "Element insertAdjacentHTML", true)?;
  let doc = dom(|dom| dom.node(node).doc);
  let (parent, before, context) = dom(|dom| match position.as_str() {
    "beforebegin" => (dom.node(node).parent, Some(node), dom.node(node).parent),
    "afterbegin" => (Some(node), dom.node(node).first_child, Some(node)),
    "beforeend" => (Some(node), None, Some(node)),
    "afterend" => (dom.node(node).parent, dom.node(node).next, dom.node(node).parent),
    _ => (None, None, None),
  });
  if !matches!(position.as_str(), "beforebegin" | "afterbegin" | "beforeend" | "afterend") {
    return Err(Throw::Dom("SyntaxError", format!("Failed to execute 'insertAdjacentHTML' on 'Element': The value provided ('{position}') is not one of 'beforeBegin', 'afterBegin', 'beforeEnd', or 'afterEnd'.")));
  }
  let Some(parent) = parent else {
    return Err(Throw::Dom("NoModificationAllowedError", "Failed to execute 'insertAdjacentHTML' on 'Element': The element has no parent.".into()));
  };
  let local = context.map(|context| dom(|dom| dom.local_name(context).to_string())).filter(|name| !name.is_empty()).unwrap_or_else(|| "body".into());
  let fragment = crate::html::parse_fragment(doc, &local, Ns::Html, &markup);
  insert_node(scope, parent, fragment, before);
  Ok(())
});

fn adjacent<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    node: NodeId,
    position: &str,
    child: NodeId,
) -> Result<bool, Throw> {
    let (parent, before) = dom(|dom| match position {
        "beforebegin" => (dom.node(node).parent, Some(node)),
        "afterbegin" => (Some(node), dom.node(node).first_child),
        "beforeend" => (Some(node), None),
        "afterend" => (dom.node(node).parent, dom.node(node).next),
        _ => (None, None),
    });
    if !matches!(
        position,
        "beforebegin" | "afterbegin" | "beforeend" | "afterend"
    ) {
        return Err(Throw::Dom(
            "SyntaxError",
            format!(
                "Failed to execute 'insertAdjacentElement' on 'Element': The value provided ('{position}') is not one of 'beforeBegin', 'afterBegin', 'beforeEnd', or 'afterEnd'."
            ),
        ));
    }
    let Some(parent) = parent else {
        return Ok(false);
    };
    insert_node(scope, parent, child, before);
    Ok(true)
}

h!(insert_adjacent_element(scope, args, rv) {
  let node = host::this_node(scope, args)?;
  let position = arg_string(scope, args, 0)?.to_ascii_lowercase();
  let child = arg_node(scope, args, 1, "insertAdjacentElement", "Element")?;
  if adjacent(scope, node, &position, child)? {
    rv.set(args.get(1));
  } else {
    rv.set_null();
  }
  Ok(())
});

h!(insert_adjacent_text(scope, args, rv) {
  let node = host::this_node(scope, args)?;
  let position = arg_string(scope, args, 0)?.to_ascii_lowercase();
  let text = arg_string(scope, args, 1)?;
  let child = dom_mut(|dom| {
    let doc = dom.node(node).doc;
    dom.add(doc, NodeData::Text(text))
  });
  adjacent(scope, node, &position, child)?;
  Ok(())
});

h!(get_elements_by_tag_name(scope, args, rv) {
  let node = host::this_node(scope, args)?;
  need(args, 1, "getElementsByTagName", "Element")?;
  let name = arg_string(scope, args, 0)?;
  let collection = crate::impls::collections::live_collection(scope, node, crate::impls::collections::Filter::Tag(name));
  rv.set(collection.into());
  Ok(())
});

h!(get_elements_by_tag_name_ns(scope, args, rv) {
  let node = host::this_node(scope, args)?;
  let ns = arg_opt_string(scope, args, 0)?;
  let name = arg_string(scope, args, 1)?;
  let collection = crate::impls::collections::live_collection(scope, node, crate::impls::collections::Filter::TagNs(ns, name));
  rv.set(collection.into());
  Ok(())
});

h!(get_elements_by_class_name(scope, args, rv) {
  let node = host::this_node(scope, args)?;
  need(args, 1, "getElementsByClassName", "Element")?;
  let names = arg_string(scope, args, 0)?;
  let classes: Vec<String> = names.split_ascii_whitespace().map(str::to_string).collect();
  let collection = crate::impls::collections::live_collection(scope, node, crate::impls::collections::Filter::Class(classes));
  rv.set(collection.into());
  Ok(())
});

h!(get_elements_by_name(scope, args, rv) {
  let node = host::this_node(scope, args)?;
  let name = arg_string(scope, args, 0)?;
  let found: Vec<NodeId> = dom(|dom| dom.element_descendants(node).into_iter().filter(|id| dom.attr(*id, "name") == Some(name.as_str())).collect());
  let list = crate::impls::collections::static_node_list(scope, found);
  rv.set(list.into());
  Ok(())
});

fn selector_error(method: &str, iface: &str, selector: &str) -> Throw {
    Throw::Dom(
        "SyntaxError",
        format!("Failed to execute '{method}' on '{iface}': '{selector}' is not a valid selector."),
    )
}

fn this_iface<'s>(scope: &mut v8::PinScope<'s, '_>, node: NodeId) -> &'static str {
    let _ = scope;
    dom(|dom| match dom.node(node).data {
        NodeData::Document(_) => "Document",
        NodeData::Fragment | NodeData::ShadowRoot { .. } => "DocumentFragment",
        _ => "Element",
    })
}

h!(query_selector(scope, args, rv) {
  let node = host::this_node(scope, args)?;
  let iface = this_iface(scope, node);
  need(args, 1, "querySelector", iface)?;
  let text = arg_string(scope, args, 0)?;
  let selector = crate::selectors::parse(&text).ok_or_else(|| selector_error("querySelector", iface, &text))?;
  let found = dom(|dom| dom.descendants(node).into_iter().find(|id| dom.node(*id).is_element() && crate::selectors::matches(dom, &selector, *id, Some(node))));
  set_node(scope, rv, found)
});

h!(query_selector_all(scope, args, rv) {
  let node = host::this_node(scope, args)?;
  let iface = this_iface(scope, node);
  need(args, 1, "querySelectorAll", iface)?;
  let text = arg_string(scope, args, 0)?;
  let selector = crate::selectors::parse(&text).ok_or_else(|| selector_error("querySelectorAll", iface, &text))?;
  let found: Vec<NodeId> = dom(|dom| dom.descendants(node).into_iter().filter(|id| dom.node(*id).is_element() && crate::selectors::matches(dom, &selector, *id, Some(node))).collect());
  let list = crate::impls::collections::static_node_list(scope, found);
  rv.set(list.into());
  Ok(())
});

h!(matches(scope, args, rv) {
  let node = host::this_node(scope, args)?;
  need(args, 1, "matches", "Element")?;
  let text = arg_string(scope, args, 0)?;
  let selector = crate::selectors::parse(&text).ok_or_else(|| selector_error("matches", "Element", &text))?;
  rv.set_bool(dom(|dom| crate::selectors::matches(dom, &selector, node, Some(node))));
  Ok(())
});

h!(closest(scope, args, rv) {
  let node = host::this_node(scope, args)?;
  need(args, 1, "closest", "Element")?;
  let text = arg_string(scope, args, 0)?;
  let selector = crate::selectors::parse(&text).ok_or_else(|| selector_error("closest", "Element", &text))?;
  let found = dom(|dom| {
    let mut current = Some(node);
    while let Some(id) = current {
      if dom.node(id).is_element() && crate::selectors::matches(dom, &selector, id, Some(node)) {
        return Some(id);
      }
      current = dom.parent_element(id);
    }
    None
  });
  set_node(scope, rv, found)
});

h!(get_element_by_id(scope, args, rv) {
  let node = host::this_node(scope, args)?;
  need(args, 1, "getElementById", "Document")?;
  let id = arg_string(scope, args, 0)?;
  let found = dom(|dom| dom.get_element_by_id(node, &id));
  set_node(scope, rv, found)
});

h!(character_data_get(scope, args, rv) {
  let node = host::this_node(scope, args)?;
  let text = dom(|dom| dom.text(node).unwrap_or("").to_string());
  set_str(scope, rv, &text)
});

h!(character_data_set(scope, args, rv) {
  let node = host::this_node(scope, args)?;
  let value = if args.get(0).is_null() { String::new() } else { arg_string(scope, args, 0)? };
  set_data(scope, node, value);
  Ok(())
});

fn utf16(text: &str) -> Vec<u16> {
    text.encode_utf16().collect()
}

h!(character_data_length(scope, args, rv) {
  let node = host::this_node(scope, args)?;
  rv.set_uint32(dom(|dom| dom.text(node).map(|text| text.encode_utf16().count()).unwrap_or(0)) as u32);
  Ok(())
});

fn edit_data<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    node: NodeId,
    method: &str,
    offset: u32,
    count: u32,
    insert: &str,
) -> Res {
    let text = dom(|dom| dom.text(node).unwrap_or("").to_string());
    let units = utf16(&text);
    let length = units.len() as u32;
    if offset > length {
        return Err(Throw::Dom(
            "IndexSizeError",
            format!(
                "Failed to execute '{method}' on 'CharacterData': The offset {offset} is greater than the node's length ({length})."
            ),
        ));
    }
    let end = offset.saturating_add(count).min(length);
    let mut result: Vec<u16> = units[..offset as usize].to_vec();
    result.extend(insert.encode_utf16());
    result.extend_from_slice(&units[end as usize..]);
    set_data(scope, node, String::from_utf16_lossy(&result));
    Ok(())
}

h!(append_data(scope, args, rv) {
  let node = host::this_node(scope, args)?;
  need(args, 1, "appendData", "CharacterData")?;
  let extra = arg_string(scope, args, 0)?;
  let text = dom(|dom| dom.text(node).unwrap_or("").to_string());
  set_data(scope, node, text + &extra);
  Ok(())
});

h!(insert_data(scope, args, rv) {
  let node = host::this_node(scope, args)?;
  need(args, 2, "insertData", "CharacterData")?;
  let offset = arg_u32(scope, args, 0)?;
  let extra = arg_string(scope, args, 1)?;
  edit_data(scope, node, "insertData", offset, 0, &extra)
});

h!(delete_data(scope, args, rv) {
  let node = host::this_node(scope, args)?;
  need(args, 2, "deleteData", "CharacterData")?;
  let offset = arg_u32(scope, args, 0)?;
  let count = arg_u32(scope, args, 1)?;
  edit_data(scope, node, "deleteData", offset, count, "")
});

h!(replace_data(scope, args, rv) {
  let node = host::this_node(scope, args)?;
  need(args, 3, "replaceData", "CharacterData")?;
  let offset = arg_u32(scope, args, 0)?;
  let count = arg_u32(scope, args, 1)?;
  let extra = arg_string(scope, args, 2)?;
  edit_data(scope, node, "replaceData", offset, count, &extra)
});

h!(substring_data(scope, args, rv) {
  let node = host::this_node(scope, args)?;
  need(args, 2, "substringData", "CharacterData")?;
  let offset = arg_u32(scope, args, 0)?;
  let count = arg_u32(scope, args, 1)?;
  let units = utf16(&dom(|dom| dom.text(node).unwrap_or("").to_string()));
  let length = units.len() as u32;
  if offset > length {
    return Err(Throw::Dom("IndexSizeError", format!("Failed to execute 'substringData' on 'CharacterData': The offset {offset} is greater than the node's length ({length}).")));
  }
  let end = offset.saturating_add(count).min(length);
  set_str(scope, rv, &String::from_utf16_lossy(&units[offset as usize..end as usize]))
});

h!(split_text(scope, args, rv) {
  let node = host::this_node(scope, args)?;
  let offset = arg_u32(scope, args, 0)?;
  let units = utf16(&dom(|dom| dom.text(node).unwrap_or("").to_string()));
  if offset as usize > units.len() {
    return Err(Throw::Dom("IndexSizeError", format!("Failed to execute 'splitText' on 'Text': The offset {offset} is larger than the Text node's length.")));
  }
  let tail = String::from_utf16_lossy(&units[offset as usize..]);
  let head = String::from_utf16_lossy(&units[..offset as usize]);
  let new_node = dom_mut(|dom| {
    let doc = dom.node(node).doc;
    let new_node = dom.add(doc, NodeData::Text(tail));
    if let Some(parent) = dom.node(node).parent {
      let next = dom.node(node).next;
      dom.insert(parent, new_node, next);
    }
    dom.set_character_data(node, head);
    new_node
  });
  run_insertion_steps(scope);
  set_node(scope, rv, Some(new_node))
});

h!(whole_text(scope, args, rv) {
  let node = host::this_node(scope, args)?;
  let text = dom(|dom| dom.text(node).unwrap_or("").to_string());
  set_str(scope, rv, &text)
});

h!(text_constructor(scope, args, rv) {
  let text = if args.length() > 0 { arg_string(scope, args, 0)? } else { String::new() };
  let realm = host::realm_of_context(scope);
  let doc = with(|host| host.realms[realm as usize].doc);
  let node = dom_mut(|dom| dom.add(doc, NodeData::Text(text)));
  bind_node(scope, args, node);
  Ok(())
});

h!(comment_constructor(scope, args, rv) {
  let text = if args.length() > 0 { arg_string(scope, args, 0)? } else { String::new() };
  let realm = host::realm_of_context(scope);
  let doc = with(|host| host.realms[realm as usize].doc);
  let node = dom_mut(|dom| dom.add(doc, NodeData::Comment(text)));
  bind_node(scope, args, node);
  Ok(())
});

h!(fragment_constructor(scope, args, rv) {
  let realm = host::realm_of_context(scope);
  let doc = with(|host| host.realms[realm as usize].doc);
  let node = dom_mut(|dom| dom.add(doc, NodeData::Fragment));
  bind_node(scope, args, node);
  Ok(())
});

pub fn bind_node<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    args: &v8::FunctionCallbackArguments<'s>,
    node: NodeId,
) {
    let id = host::adopt_this(scope, args.this(), host::Backing::Node(node));
    with(|host| host.dom.node_mut(node).obj = Some(id));
}

h!(doctype_name(scope, args, rv) {
  let node = host::this_node(scope, args)?;
  let name = dom(|dom| match &dom.node(node).data {
    NodeData::Doctype { name, .. } => name.clone(),
    _ => String::new(),
  });
  set_str(scope, rv, &name)
});

h!(doctype_public(scope, args, rv) {
  let node = host::this_node(scope, args)?;
  let value = dom(|dom| match &dom.node(node).data {
    NodeData::Doctype { public_id, .. } => public_id.clone(),
    _ => String::new(),
  });
  set_str(scope, rv, &value)
});

h!(doctype_system(scope, args, rv) {
  let node = host::this_node(scope, args)?;
  let value = dom(|dom| match &dom.node(node).data {
    NodeData::Doctype { system_id, .. } => system_id.clone(),
    _ => String::new(),
  });
  set_str(scope, rv, &value)
});

pub fn entries() -> Vec<Entry> {
    use Kind::*;
    vec![
        ("Node", "nodeType", Get, node_type),
        ("Node", "nodeName", Get, get_node_name),
        ("Node", "baseURI", Get, base_uri),
        ("Node", "isConnected", Get, is_connected),
        ("Node", "ownerDocument", Get, owner_document),
        ("Node", "parentNode", Get, parent_node),
        ("Node", "parentElement", Get, parent_element),
        ("Node", "childNodes", Get, child_nodes),
        ("Node", "firstChild", Get, first_child),
        ("Node", "lastChild", Get, last_child),
        ("Node", "previousSibling", Get, previous_sibling),
        ("Node", "nextSibling", Get, next_sibling),
        ("Node", "nodeValue", Get, get_node_value),
        ("Node", "nodeValue", Set, set_node_value),
        ("Node", "textContent", Get, get_text_content),
        ("Node", "textContent", Set, set_text_content),
        ("Node", "getRootNode", Method, get_root_node),
        ("Node", "hasChildNodes", Method, has_child_nodes),
        ("Node", "normalize", Method, normalize),
        ("Node", "cloneNode", Method, clone_node_method),
        ("Node", "isEqualNode", Method, is_equal_node),
        ("Node", "isSameNode", Method, is_same_node),
        (
            "Node",
            "compareDocumentPosition",
            Method,
            compare_document_position,
        ),
        ("Node", "contains", Method, contains),
        ("Node", "lookupNamespaceURI", Method, lookup_namespace_uri),
        ("Node", "insertBefore", Method, insert_before),
        ("Node", "appendChild", Method, append_child),
        ("Node", "replaceChild", Method, replace_child),
        ("Node", "removeChild", Method, remove_child),
        ("Element", "namespaceURI", Get, namespace_uri),
        ("Element", "prefix", Get, prefix),
        ("Element", "localName", Get, local_name),
        ("Element", "tagName", Get, tag_name),
        ("Element", "id", Get, get_id),
        ("Element", "id", Set, set_id),
        ("Element", "className", Get, get_class_name),
        ("Element", "className", Set, set_class_name),
        ("Element", "slot", Get, get_slot),
        ("Element", "classList", Get, class_list),
        ("Element", "attributes", Get, attributes),
        ("Element", "shadowRoot", Get, shadow_root),
        ("Element", "getAttributeNames", Method, get_attribute_names),
        ("Element", "getAttribute", Method, get_attribute),
        ("Element", "getAttributeNS", Method, get_attribute_ns),
        ("Element", "setAttribute", Method, set_attribute),
        ("Element", "setAttributeNS", Method, set_attribute_ns),
        ("Element", "removeAttribute", Method, remove_attribute),
        ("Element", "removeAttributeNS", Method, remove_attribute_ns),
        ("Element", "toggleAttribute", Method, toggle_attribute),
        ("Element", "hasAttribute", Method, has_attribute),
        ("Element", "hasAttributeNS", Method, has_attribute_ns),
        ("Element", "hasAttributes", Method, has_attributes),
        ("Element", "getAttributeNode", Method, get_attribute_node),
        ("Element", "attachShadow", Method, attach_shadow),
        ("Element", "closest", Method, closest),
        ("Element", "matches", Method, matches),
        ("Element", "webkitMatchesSelector", Method, matches),
        (
            "Element",
            "getElementsByTagName",
            Method,
            get_elements_by_tag_name,
        ),
        (
            "Element",
            "getElementsByTagNameNS",
            Method,
            get_elements_by_tag_name_ns,
        ),
        (
            "Element",
            "getElementsByClassName",
            Method,
            get_elements_by_class_name,
        ),
        (
            "Element",
            "insertAdjacentElement",
            Method,
            insert_adjacent_element,
        ),
        (
            "Element",
            "insertAdjacentText",
            Method,
            insert_adjacent_text,
        ),
        (
            "Element",
            "insertAdjacentHTML",
            Method,
            insert_adjacent_html,
        ),
        ("Element", "innerHTML", Get, get_inner_html),
        ("Element", "innerHTML", Set, set_inner_html),
        ("Element", "outerHTML", Get, get_outer_html),
        ("Element", "outerHTML", Set, set_outer_html),
        ("Element", "children", Get, children),
        ("Element", "firstElementChild", Get, first_element_child),
        ("Element", "lastElementChild", Get, last_element_child),
        ("Element", "childElementCount", Get, child_element_count),
        (
            "Element",
            "previousElementSibling",
            Get,
            previous_element_sibling,
        ),
        ("Element", "nextElementSibling", Get, next_element_sibling),
        ("Element", "before", Method, before),
        ("Element", "after", Method, after),
        ("Element", "replaceWith", Method, replace_with),
        ("Element", "remove", Method, remove),
        ("Element", "prepend", Method, prepend),
        ("Element", "append", Method, append),
        ("Element", "replaceChildren", Method, replace_children),
        ("Element", "querySelector", Method, query_selector),
        ("Element", "querySelectorAll", Method, query_selector_all),
        ("Document", "children", Get, children),
        ("Document", "firstElementChild", Get, first_element_child),
        ("Document", "lastElementChild", Get, last_element_child),
        ("Document", "childElementCount", Get, child_element_count),
        ("Document", "prepend", Method, prepend),
        ("Document", "append", Method, append),
        ("Document", "replaceChildren", Method, replace_children),
        ("Document", "querySelector", Method, query_selector),
        ("Document", "querySelectorAll", Method, query_selector_all),
        ("Document", "getElementById", Method, get_element_by_id),
        (
            "Document",
            "getElementsByTagName",
            Method,
            get_elements_by_tag_name,
        ),
        (
            "Document",
            "getElementsByTagNameNS",
            Method,
            get_elements_by_tag_name_ns,
        ),
        (
            "Document",
            "getElementsByClassName",
            Method,
            get_elements_by_class_name,
        ),
        (
            "Document",
            "getElementsByName",
            Method,
            get_elements_by_name,
        ),
        ("DocumentFragment", "children", Get, children),
        (
            "DocumentFragment",
            "firstElementChild",
            Get,
            first_element_child,
        ),
        (
            "DocumentFragment",
            "lastElementChild",
            Get,
            last_element_child,
        ),
        (
            "DocumentFragment",
            "childElementCount",
            Get,
            child_element_count,
        ),
        ("DocumentFragment", "prepend", Method, prepend),
        ("DocumentFragment", "append", Method, append),
        (
            "DocumentFragment",
            "replaceChildren",
            Method,
            replace_children,
        ),
        ("DocumentFragment", "querySelector", Method, query_selector),
        (
            "DocumentFragment",
            "querySelectorAll",
            Method,
            query_selector_all,
        ),
        (
            "DocumentFragment",
            "getElementById",
            Method,
            get_element_by_id,
        ),
        (
            "DocumentFragment",
            "constructor",
            Construct,
            fragment_constructor,
        ),
        ("ShadowRoot", "host", Get, shadow_host),
        ("ShadowRoot", "mode", Get, shadow_mode),
        ("ShadowRoot", "innerHTML", Get, get_inner_html),
        ("ShadowRoot", "innerHTML", Set, set_inner_html),
        ("CharacterData", "data", Get, character_data_get),
        ("CharacterData", "data", Set, character_data_set),
        ("CharacterData", "length", Get, character_data_length),
        ("CharacterData", "appendData", Method, append_data),
        ("CharacterData", "insertData", Method, insert_data),
        ("CharacterData", "deleteData", Method, delete_data),
        ("CharacterData", "replaceData", Method, replace_data),
        ("CharacterData", "substringData", Method, substring_data),
        ("CharacterData", "before", Method, before),
        ("CharacterData", "after", Method, after),
        ("CharacterData", "replaceWith", Method, replace_with),
        ("CharacterData", "remove", Method, remove),
        (
            "CharacterData",
            "previousElementSibling",
            Get,
            previous_element_sibling,
        ),
        (
            "CharacterData",
            "nextElementSibling",
            Get,
            next_element_sibling,
        ),
        ("DocumentType", "remove", Method, remove),
        ("DocumentType", "name", Get, doctype_name),
        ("DocumentType", "publicId", Get, doctype_public),
        ("DocumentType", "systemId", Get, doctype_system),
        ("Text", "splitText", Method, split_text),
        ("Text", "wholeText", Get, whole_text),
        ("Text", "constructor", Construct, text_constructor),
        ("Comment", "constructor", Construct, comment_constructor),
        ("Attr", "name", Get, attr_name),
        ("Attr", "localName", Get, local_name),
        ("Attr", "namespaceURI", Get, namespace_uri),
        ("Attr", "prefix", Get, prefix),
        ("Attr", "value", Get, attr_value),
        ("Attr", "value", Set, character_data_set),
        ("Attr", "ownerElement", Get, attr_owner),
        ("Attr", "specified", Get, attr_specified),
    ]
}
