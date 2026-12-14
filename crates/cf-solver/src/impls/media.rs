use super::util::*;
use crate::bindings::{Kind, v8_str};
use crate::dom::NodeId;
use crate::h;
use crate::host::{self, dom, with};
use crate::impls::Entry;
use crate::net::{self, Request};
use std::cell::RefCell;
use std::collections::HashMap;

#[derive(Clone, Copy, PartialEq)]
enum State {
    Unavailable,
    Loading,
    Complete(u32, u32),
    Broken,
}

thread_local! {
  static IMAGES: RefCell<HashMap<NodeId, (u64, State)>> = RefCell::new(HashMap::new());
  static GENERATION: RefCell<u64> = const { RefCell::new(0) };
}

pub fn image_size(bytes: &[u8]) -> Option<(u32, u32)> {
    let u32_be = |offset: usize| -> Option<u32> {
        Some(u32::from_be_bytes(
            bytes.get(offset..offset + 4)?.try_into().ok()?,
        ))
    };
    let u16_le = |offset: usize| -> Option<u32> {
        Some(u16::from_le_bytes(bytes.get(offset..offset + 2)?.try_into().ok()?) as u32)
    };
    let u16_be = |offset: usize| -> Option<u32> {
        Some(u16::from_be_bytes(bytes.get(offset..offset + 2)?.try_into().ok()?) as u32)
    };
    let u32_le = |offset: usize| -> Option<u32> {
        Some(u32::from_le_bytes(
            bytes.get(offset..offset + 4)?.try_into().ok()?,
        ))
    };
    if bytes.len() >= 24 && u32_be(0)? == 0x89504e47 && u32_be(12)? == 0x49484452 {
        return Some((u32_be(16)?, u32_be(20)?));
    }
    if bytes.len() >= 10 && bytes.starts_with(b"GIF") {
        return Some((u16_le(6)?, u16_le(8)?));
    }
    if bytes.len() >= 30 && u32_be(0)? == 0x52494646 && u32_be(8)? == 0x57454250 {
        let format = u32_be(12)?;
        if format == 0x56503858 {
            return Some((1 + (u32_le(24)? & 0xffffff), 1 + (u32_le(27)? & 0xffffff)));
        }
        if format == 0x56503820 {
            return Some((u16_le(26)? & 0x3fff, u16_le(28)? & 0x3fff));
        }
        if format == 0x5650384c {
            let packed = u32_le(21)?;
            return Some((1 + (packed & 0x3fff), 1 + ((packed >> 14) & 0x3fff)));
        }
    }
    if bytes.len() >= 4 && bytes[0] == 0xff && bytes[1] == 0xd8 {
        let mut offset = 2;
        while offset + 9 < bytes.len() && bytes[offset] == 0xff {
            let marker = bytes[offset + 1];
            let length = u16_be(offset + 2)? as usize;
            if (0xc0..=0xcf).contains(&marker) && marker != 0xc4 && marker != 0xc8 && marker != 0xcc
            {
                return Some((u16_be(offset + 7)?, u16_be(offset + 5)?));
            }
            offset += 2 + length;
        }
    }
    None
}

fn state(node: NodeId) -> State {
    IMAGES.with(|images| {
        images
            .borrow()
            .get(&node)
            .map(|(_, state)| *state)
            .unwrap_or(State::Unavailable)
    })
}

pub fn image_src_changed<'s>(scope: &mut v8::PinScope<'s, '_>, node: NodeId) {
    let _ = scope;
    let (src, base) = dom(|dom| {
        (
            dom.attr(node, "src").map(str::to_string),
            dom.doc_data(dom.node(node).doc).url.clone(),
        )
    });
    let generation = GENERATION.with(|generation| {
        let mut generation = generation.borrow_mut();
        *generation += 1;
        *generation
    });
    let Some(src) = src.filter(|src| !src.trim().is_empty()) else {
        IMAGES.with(|images| {
            images
                .borrow_mut()
                .insert(node, (generation, State::Unavailable))
        });
        return;
    };
    let Some(realm) = crate::impls::scripts::realm_of_node(node) else {
        return;
    };
    let url = crate::impls::location::resolve_url(&base, src.trim());
    IMAGES.with(|images| {
        images
            .borrow_mut()
            .insert(node, (generation, State::Loading))
    });
    if let Some(data) = url.strip_prefix("data:") {
        let bytes = data
            .split_once(',')
            .map(|(meta, payload)| {
                if meta.ends_with(";base64") {
                    crate::impls::window::base64_decode(payload).unwrap_or_default()
                } else {
                    payload.as_bytes().to_vec()
                }
            })
            .unwrap_or_default();
        finish(node, generation, image_size(&bytes));
        host::queue_task(realm, Box::new(move |scope| fire(scope, node, generation)));
        return;
    }
    let (label, referrer) = with(|host| {
        (
            host.realms[realm as usize].label,
            host.realms[realm as usize].url.clone(),
        )
    });
    let request = Request {
        method: "GET".into(),
        url,
        headers: Vec::new(),
        body: None,
        context: label,
        kind: "image",
        referrer: Some(referrer),
    };
    crate::impls::scripts::delay_load(realm);
    net::send(
        request,
        Box::new(move |scope, response| {
            let size = response
                .ok()
                .filter(|response| (200..300).contains(&response.status))
                .and_then(|response| image_size(&response.body));
            finish(node, generation, size);
            fire(scope, node, generation);
            crate::impls::scripts::release_load(scope, realm);
        }),
    );
}

fn finish(node: NodeId, generation: u64, size: Option<(u32, u32)>) {
    IMAGES.with(|images| {
        let mut images = images.borrow_mut();
        if images.get(&node).map(|(current, _)| *current) == Some(generation) {
            images.insert(
                node,
                (
                    generation,
                    size.map(|(width, height)| State::Complete(width, height))
                        .unwrap_or(State::Broken),
                ),
            );
        }
    });
}

fn fire<'s>(scope: &mut v8::PinScope<'s, '_>, node: NodeId, generation: u64) {
    let fired = IMAGES.with(|images| {
        images
            .borrow()
            .get(&node)
            .map(|(current, state)| (*current == generation, *state))
    });
    let Some((true, state)) = fired else { return };
    let key = (node, generation);
    let already = host::with(|host| {
        let entry = host
            .misc
            .entry("image-fired")
            .or_insert_with(|| Box::new(Vec::<(NodeId, u64)>::new()));
        let list = entry.downcast_mut::<Vec<(NodeId, u64)>>().unwrap();
        if list.contains(&key) {
            true
        } else {
            list.push(key);
            false
        }
    });
    if already {
        return;
    }
    match state {
        State::Complete(..) => crate::impls::scripts::fire_element_event(scope, node, "load"),
        State::Broken => crate::impls::scripts::fire_element_event(scope, node, "error"),
        _ => {}
    }
}

h!(complete(scope, args, rv) {
  let node = host::this_node(scope, args)?;
  rv.set_bool(!matches!(state(node), State::Loading));
  Ok(())
});

h!(natural_width(scope, args, rv) {
  let node = host::this_node(scope, args)?;
  rv.set_uint32(match state(node) {
    State::Complete(width, _) => width,
    _ => 0,
  });
  Ok(())
});

h!(natural_height(scope, args, rv) {
  let node = host::this_node(scope, args)?;
  rv.set_uint32(match state(node) {
    State::Complete(_, height) => height,
    _ => 0,
  });
  Ok(())
});

fn dimension(node: NodeId, attr: &str, natural: fn(State) -> u32) -> u32 {
    dom(|dom| {
        dom.attr(node, attr)
            .and_then(|value| value.trim().parse::<u32>().ok())
    })
    .unwrap_or_else(|| natural(state(node)))
}

h!(image_width(scope, args, rv) {
  let node = host::this_node(scope, args)?;
  rv.set_uint32(dimension(node, "width", |state| if let State::Complete(width, _) = state { width } else { 0 }));
  Ok(())
});

h!(image_height(scope, args, rv) {
  let node = host::this_node(scope, args)?;
  rv.set_uint32(dimension(node, "height", |state| if let State::Complete(_, height) = state { height } else { 0 }));
  Ok(())
});

h!(set_image_width(scope, args, rv) {
  let node = host::this_node(scope, args)?;
  let value = arg_u32(scope, args, 0)?;
  crate::impls::node::set_attribute_now(scope, node, "width", &value.to_string());
  Ok(())
});

h!(set_image_height(scope, args, rv) {
  let node = host::this_node(scope, args)?;
  let value = arg_u32(scope, args, 0)?;
  crate::impls::node::set_attribute_now(scope, node, "height", &value.to_string());
  Ok(())
});

h!(current_src(scope, args, rv) {
  let node = host::this_node(scope, args)?;
  let src = match state(node) {
    State::Complete(..) | State::Broken => dom(|dom| dom.attr(node, "src").map(|src| crate::impls::location::resolve_url(&dom.doc_data(dom.node(node).doc).url, src))).unwrap_or_default(),
    _ => String::new(),
  };
  set_str(scope, rv, &src)
});

h!(decode(scope, args, rv) {
  let resolver = v8::PromiseResolver::new(scope).unwrap();
  let undefined = v8::undefined(scope).into();
  resolver.resolve(scope, undefined);
  rv.set(resolver.get_promise(scope).into());
  Ok(())
});

h!(can_play_type(scope, args, rv) {
  let kind = arg_string(scope, args, 0)?;
  let this = args.this();
  let local_name = v8_str(scope, "localName");
  let element = this.get(scope, local_name.into()).map(|value| value.to_rust_string_lossy(scope)).unwrap_or_default();
  let answer = crate::machine::value("canPlayType").and_then(|table| table.get(format!("{element}|{kind}").as_str())).and_then(|value| value.as_str()).unwrap_or("");
  set_str(scope, rv, answer)
});

pub fn entries() -> Vec<Entry> {
    use Kind::*;
    vec![
        ("HTMLImageElement", "complete", Get, complete),
        ("HTMLImageElement", "naturalWidth", Get, natural_width),
        ("HTMLImageElement", "naturalHeight", Get, natural_height),
        ("HTMLImageElement", "width", Get, image_width),
        ("HTMLImageElement", "height", Get, image_height),
        ("HTMLImageElement", "width", Set, set_image_width),
        ("HTMLImageElement", "height", Set, set_image_height),
        ("HTMLImageElement", "currentSrc", Get, current_src),
        ("HTMLImageElement", "decode", Method, decode),
        ("HTMLMediaElement", "canPlayType", Method, can_play_type),
    ]
}
