use crate::dom::{NodeId, RealmId};
use crate::host::{self, EventData, MouseData, dom, with};
use crate::net::{self, Request};

pub struct Navigation {
    pub url: String,
    pub status: Option<u16>,
    pub protocol: String,
    pub body: Vec<u8>,
    pub headers: Vec<(String, String)>,
}

#[derive(Clone, Debug)]
pub struct Navigated {
    pub status: u16,
    pub protocol: String,
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

#[derive(Clone, Copy)]
pub struct Geometry {
    pub client_x: f64,
    pub client_y: f64,
    pub screen_offset_x: f64,
    pub screen_offset_y: f64,
    pub target_left: f64,
    pub target_top: f64,
}

pub const DEFAULT_GEOMETRY: Geometry = Geometry {
    client_x: 91.0,
    client_y: 32.0,
    screen_offset_x: 245.0,
    screen_offset_y: 457.0,
    target_left: 9.0,
    target_top: 20.5,
};

/// Whether `node` is a checkbox input.
fn is_checkbox(node: NodeId, dom: &crate::dom::Dom) -> bool {
    dom.node(node).is_html("input")
        && dom
            .attr(node, "type")
            .map(|kind| kind.eq_ignore_ascii_case("checkbox"))
            .unwrap_or(false)
}

/// Fires a plain (non-pointer) event such as `input`/`change`/`focus` on
/// `target`, with the bubbling/composed shape a browser uses: `input` bubbles
/// and is composed, `change` bubbles, `focus`/`blur` do not bubble (their
/// `focusin`/`focusout` pair does). `related` is the focus partner for
/// focus-family events.
#[allow(clippy::too_many_arguments)]
fn fire_plain<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    realm: RealmId,
    target: NodeId,
    kind: &str,
    bubbles: bool,
    composed: bool,
    trusted: bool,
    related: Option<NodeId>,
) {
    let context = host::context_of(scope, realm);
    let scope = &mut v8::ContextScope::new(scope, context);
    let stamp = crate::impls::performance::now(realm);
    let mut event = EventData::new(kind, bubbles, false, trusted, stamp);
    event.composed = composed;
    if let Some(related) = related {
        event.related_target = Some(host::node_obj(related));
    }
    let (event_id, _) = crate::impls::events::create_event(scope, realm, "Event", event);
    let target = host::node_obj(target);
    crate::impls::events::dispatch(scope, target, event_id);
}

/// Moves focus in `realm`'s document to `node` (or clears it when `node` is
/// `target` itself for a blur): fires `blur`/`focusout` on the previously
/// focused element, then `focus`/`focusin` on the new one, and records the
/// new `activeElement`. The record lives where `HTMLElement.focus()` keeps
/// it, so a page that focuses by script and one we press agree.
fn focus_node<'s>(scope: &mut v8::PinScope<'s, '_>, realm: RealmId, doc: NodeId, node: NodeId) {
    let previous = with(|host| {
        host.misc
            .get("focus")
            .and_then(|value| value.downcast_ref::<Vec<(NodeId, NodeId)>>())
            .and_then(|focus| {
                focus
                    .iter()
                    .find(|(owner, _)| *owner == doc)
                    .map(|(_, focused)| *focused)
            })
    });
    if previous == Some(node) {
        return;
    }
    if let Some(previous) = previous {
        fire_plain(scope, realm, previous, "blur", false, false, true, Some(node));
        fire_plain(
            scope,
            realm,
            previous,
            "focusout",
            true,
            true,
            true,
            Some(node),
        );
    }
    with(|host| {
        let entry = host
            .misc
            .entry("focus")
            .or_insert_with(|| Box::new(Vec::<(NodeId, NodeId)>::new()));
        if let Some(focus) = entry.downcast_mut::<Vec<(NodeId, NodeId)>>() {
            focus.retain(|(owner, _)| *owner != doc);
            focus.push((doc, node));
        }
    });
    fire_plain(scope, realm, node, "focus", false, false, true, previous);
    fire_plain(scope, realm, node, "focusin", true, true, true, previous);
}

/// The activation behaviour a real pointer press carries and a script's
/// `.click()` does not do for us: a checkbox flips, then `input` (bubbling,
/// composed) and `change` (bubbling) fire on the control. A widget that
/// manages its own state off `click` is unaffected; one that reads
/// `checked` or listens for `change` on a delegated ancestor now sees it.
fn activate_checkbox<'s>(scope: &mut v8::PinScope<'s, '_>, realm: RealmId, target: NodeId) {
    if !dom(|dom| is_checkbox(target, dom)) {
        return;
    }
    host::dom_mut(|dom| {
        let checked = dom
            .node(target)
            .element()
            .and_then(|element| element.checked)
            .unwrap_or_else(|| dom.attr(target, "checked").is_some());
        if let Some(element) = dom.node_mut(target).element_mut() {
            element.checked = Some(!checked);
        }
    });
    fire_plain(scope, realm, target, "input", true, true, true, None);
    fire_plain(scope, realm, target, "change", true, false, true, None);
}

fn mouse(
    geometry: &Geometry,
    x: f64,
    y: f64,
    buttons: u16,
    detail: i32,
    movement: (f64, f64),
) -> MouseData {
    MouseData {
        screen_x: x + geometry.screen_offset_x,
        screen_y: y + geometry.screen_offset_y,
        client_x: x,
        client_y: y,
        button: 0,
        buttons,
        detail,
        pointer_id: 1,
        pointer_type: "mouse".into(),
        width: 1.0,
        height: 1.0,
        pressure: if buttons > 0 { 0.5 } else { 0.0 },
        is_primary: true,
        movement_x: movement.0,
        movement_y: movement.1,
        offset: Some((
            (x - geometry.target_left).ceil() + 1.0,
            (y - geometry.target_top).round(),
        )),
        layer: Some((
            (x - geometry.target_left).floor(),
            (y - geometry.target_top).round(),
        )),
    }
}

fn fire<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    realm: RealmId,
    target: NodeId,
    iface: &str,
    kind: &str,
    data: MouseData,
    trusted: bool,
) -> bool {
    let context = host::context_of(scope, realm);
    let scope = &mut v8::ContextScope::new(scope, context);
    let stamp = crate::impls::performance::now(realm);
    let mut event = EventData::new(kind, true, true, trusted, stamp);
    event.composed = true;
    event.mouse = Some(data);
    let (event_id, _) = crate::impls::events::create_event(scope, realm, iface, event);
    let target = host::node_obj(target);
    crate::impls::events::dispatch(scope, target, event_id)
}

pub fn synthetic_click<'s>(scope: &mut v8::PinScope<'s, '_>, node: NodeId, trusted: bool) {
    let Some(realm) = crate::impls::scripts::realm_of_node(node) else {
        return;
    };
    let checkbox = dom(|dom| is_checkbox(node, dom));
    if checkbox {
        host::dom_mut(|dom| {
            let checked = dom
                .node(node)
                .element()
                .and_then(|element| element.checked)
                .unwrap_or_else(|| dom.attr(node, "checked").is_some());
            if let Some(element) = dom.node_mut(node).element_mut() {
                element.checked = Some(!checked);
            }
        });
    }
    let data = MouseData {
        detail: if trusted { 1 } else { 0 },
        pointer_id: -1,
        ..Default::default()
    };
    fire(scope, realm, node, "PointerEvent", "click", data, trusted);
    if checkbox {
        // `input` bubbles and is composed, `change` bubbles: a delegated
        // listener on an ancestor hears them, as in a browser. Trusted
        // follows the click: a script's `.click()` stays untrusted.
        fire_plain(scope, realm, node, "input", true, true, trusted, None);
        fire_plain(scope, realm, node, "change", true, false, trusted, None);
    }
}

/// What a check asks to have pressed. Not every check shows a checkbox:
/// some show an ARIA check, a button, or a label standing over a control of
/// another kind. Rank the candidates by how sure they are of being the
/// prompt's own control and take the first of the best rank there is.
fn find_prompt(doc: NodeId) -> Option<NodeId> {
    dom(|dom| {
        let body = dom.body(doc)?;
        let mut roots = vec![doc];
        if let Some(shadow) = dom.node(body).element().and_then(|element| element.shadow) {
            roots.insert(0, shadow);
        }
        let mut found: [Option<NodeId>; 5] = [None, None, None, None, None];
        for root in roots {
            let mut stack = vec![root];
            while let Some(current) = stack.pop() {
                for child in dom.children(current).into_iter().rev() {
                    let role = dom.attr(child, "role");
                    let named =
                        |kind: &str| role.is_some_and(|role| role.eq_ignore_ascii_case(kind));
                    let rank = if press_and_hold(child) {
                        // A hold control is the prompt itself: press it
                        // before any checkbox a page also happens to carry.
                        Some(0)
                    } else if dom.node(child).is_html("input")
                        && dom
                            .attr(child, "type")
                            .map(|kind| kind.eq_ignore_ascii_case("checkbox"))
                            .unwrap_or(false)
                    {
                        Some(1)
                    } else if named("checkbox")
                        && !dom
                            .attr(child, "aria-checked")
                            .is_some_and(|checked| checked.eq_ignore_ascii_case("true"))
                    {
                        Some(2)
                    } else if (dom.node(child).is_html("button") || named("button"))
                        && dom.attr(child, "disabled").is_none()
                    {
                        Some(3)
                    } else if dom.node(child).is_html("label") {
                        Some(4)
                    } else {
                        None
                    };
                    if let Some(rank) = rank.filter(|rank| found[*rank].is_none()) {
                        found[rank] = Some(child);
                    }
                    stack.push(child);
                    if let Some(shadow) =
                        dom.node(child).element().and_then(|element| element.shadow)
                    {
                        stack.push(shadow);
                    }
                }
            }
        }
        found.into_iter().flatten().next()
    })
}

/// Whether `node` is a press-and-hold control: a `role="button"` (or a
/// button-like element) whose own text or attributes name the gesture —
/// "Press & Hold", "Hold to confirm", "Keep holding". Such a control
/// completes only after a sustained hold, so `click_prompt` holds the
/// pointer down instead of releasing at once.
fn press_and_hold(node: NodeId) -> bool {
    dom(|dom| {
        let mut text = dom.child_text(node);
        for id in dom.descendants(node) {
            text.push_str(&dom.child_text(id));
            text.push(' ');
        }
        let text = text.to_ascii_lowercase();
        let named = |attr: &str| {
            dom.attr(node, attr)
                .map(|value| value.to_ascii_lowercase())
                .unwrap_or_default()
        };
        let haystack = format!(
            "{text} {} {} {}",
            named("aria-label"),
            named("title"),
            named("id")
        );
        (haystack.contains("hold") && haystack.contains("press"))
            || haystack.contains("press & hold")
            || haystack.contains("press and hold")
            || haystack.contains("hold to confirm")
            || haystack.contains("keep holding")
            || haystack.contains("px-captcha")
    })
}

fn closest_label(node: NodeId) -> NodeId {
    dom(|dom| {
        let mut current = Some(node);
        while let Some(id) = current {
            if dom.node(id).is_html("label") {
                return id;
            }
            current = dom
                .node(id)
                .parent
                .filter(|parent| dom.node(*parent).is_element());
        }
        node
    })
}

fn cross_page<'s>(scope: &mut v8::PinScope<'s, '_>, page: RealmId) {
    let geometry = Geometry {
        client_x: 0.0,
        client_y: 0.0,
        screen_offset_x: 10.0,
        screen_offset_y: 153.0,
        target_left: 0.0,
        target_top: 0.0,
    };
    let doc = with(|host| host.realms[page as usize].doc);
    let stops: Vec<NodeId> = dom(|dom| {
        let html = dom.document_element(doc).unwrap_or(doc);
        let body = dom.body(doc).unwrap_or(html);
        let first = dom.element_children(body).first().copied().unwrap_or(body);
        let last = dom.element_children(body).last().copied().unwrap_or(body);
        vec![html, body, first, last]
    });
    let mut previous: Option<NodeId> = None;
    let steps = 11;
    for step in 0..steps {
        let target = stops[((step * stops.len()) / steps).min(stops.len() - 1)];
        let x = 900.0 - step as f64 * 52.0;
        let y = 640.0 - step as f64 * 27.0;
        if Some(target) != previous {
            if let Some(previous) = previous {
                fire(
                    scope,
                    page,
                    previous,
                    "PointerEvent",
                    "pointerout",
                    mouse(&geometry, x, y, 0, 0, (0.0, 0.0)),
                    true,
                );
                fire(
                    scope,
                    page,
                    previous,
                    "MouseEvent",
                    "mouseout",
                    mouse(&geometry, x, y, 0, 0, (0.0, 0.0)),
                    true,
                );
            }
            fire(
                scope,
                page,
                target,
                "PointerEvent",
                "pointerover",
                mouse(&geometry, x, y, 0, 0, (0.0, 0.0)),
                true,
            );
            fire(
                scope,
                page,
                target,
                "MouseEvent",
                "mouseover",
                mouse(&geometry, x, y, 0, 0, (0.0, 0.0)),
                true,
            );
            previous = Some(target);
        }
        fire(
            scope,
            page,
            target,
            "PointerEvent",
            "pointermove",
            mouse(&geometry, x, y, 0, 0, (-52.0, -27.0)),
            true,
        );
        fire(
            scope,
            page,
            target,
            "MouseEvent",
            "mousemove",
            mouse(&geometry, x, y, 0, 0, (-52.0, -27.0)),
            true,
        );
    }
}

pub fn click_prompt<'s>(scope: &mut v8::PinScope<'s, '_>) -> bool {
    // The prompt usually lives in the check's own frame, but some checks
    // stand the control in the main document itself; when no frame is open
    // to press in, fall back to the page realm.
    let frame = with(|host| {
        host.realms
            .iter()
            .enumerate()
            .rev()
            .find(|(_, realm)| realm.kind == host::RealmKind::Frame && !realm.closed)
            .or_else(|| {
                host.realms
                    .iter()
                    .enumerate()
                    .rev()
                    .find(|(_, realm)| realm.kind == host::RealmKind::Page && !realm.closed)
            })
            .map(|(index, _)| index as RealmId)
    });
    let Some(frame) = frame else { return false };
    let doc = with(|host| host.realms[frame as usize].doc);
    let Some(target) = find_prompt(doc) else {
        host::log("prompt not found");
        return false;
    };
    // A checkbox is pressed through the label that wraps it; every other
    // prompt stands where it is and is pressed there.
    let press = if dom(|dom| dom.node(target).is_html("input")) {
        closest_label(target)
    } else {
        target
    };
    let geometry = DEFAULT_GEOMETRY;
    let style = std::env::var("CF_CLICK").unwrap_or_default();
    // Travel lands where the prompt's realm answers for its own page; a
    // realm without a parent above it travels over itself.
    let page = with(|host| host.realms[frame as usize].parent).unwrap_or(frame);
    if !style.contains("no-travel") {
        cross_page(scope, page);
        let html = dom(|dom| dom.document_element(doc)).unwrap_or(doc);
        let steps = 12;
        for step in 0..steps {
            let progress = (step + 1) as f64 / steps as f64;
            let x = (geometry.client_x + (1.0 - progress) * 180.0).round();
            let y = (geometry.client_y
                + (1.0 - progress) * 20.0 * (progress * std::f64::consts::PI).sin())
            .round();
            let stop = if step < steps - 3 { html } else { press };
            fire(
                scope,
                frame,
                stop,
                "PointerEvent",
                "pointermove",
                mouse(&geometry, x, y, 0, 0, (-15.0, 1.0)),
                true,
            );
            fire(
                scope,
                frame,
                stop,
                "MouseEvent",
                "mousemove",
                mouse(&geometry, x, y, 0, 0, (-15.0, 1.0)),
                true,
            );
        }
    }
    let (x, y) = (geometry.client_x, geometry.client_y);
    // A press focuses its control first (after `mousedown` in a browser, but
    // before it here so `activeElement` is settled for the whole sequence):
    // `blur`/`focusout` leave the old element, `focus`/`focusin` land here.
    focus_node(scope, frame, doc, target);
    fire(
        scope,
        frame,
        press,
        "PointerEvent",
        "pointerover",
        mouse(&geometry, x, y, 0, 0, (0.0, 0.0)),
        true,
    );
    fire(
        scope,
        frame,
        press,
        "MouseEvent",
        "mouseover",
        mouse(&geometry, x, y, 0, 0, (0.0, 0.0)),
        true,
    );
    fire(
        scope,
        frame,
        press,
        "PointerEvent",
        "pointerdown",
        mouse(&geometry, x, y, 1, 0, (0.0, 0.0)),
        true,
    );
    fire(
        scope,
        frame,
        press,
        "MouseEvent",
        "mousedown",
        mouse(&geometry, x, y, 1, 1, (0.0, 0.0)),
        true,
    );
    // A press-and-hold control completes only after a sustained hold
    // (~1.5-4 s), tracked from the pointerdown's timestamp: keep the button
    // down with small movement events until the hold is long enough, then
    // release. A plain click releases at once, as before.
    if press_and_hold(target) {
        let context = host::context_of(scope, frame);
        let scope = &mut v8::ContextScope::new(scope, context);
        let mut held_ms = 0.0_f64;
        while held_ms < 2_000.0 {
            held_ms += 200.0;
            let sway = ((held_ms / 200.0) as i32 % 2) as f64 - 0.5;
            fire(
                scope,
                frame,
                press,
                "PointerEvent",
                "pointermove",
                mouse(&geometry, x + sway, y, 1, 0, (sway, 0.0)),
                true,
            );
            fire(
                scope,
                frame,
                press,
                "MouseEvent",
                "mousemove",
                mouse(&geometry, x + sway, y, 1, 0, (sway, 0.0)),
                true,
            );
            // Let the page's timers run while held, as a held pointer does:
            // the control measures elapsed time from its own clock.
            crate::runtime::run_until(
                scope,
                std::time::Instant::now() + std::time::Duration::from_millis(200),
                || false,
            );
        }
    }
    fire(
        scope,
        frame,
        press,
        "PointerEvent",
        "pointerup",
        mouse(&geometry, x, y, 0, 0, (0.0, 0.0)),
        true,
    );
    fire(
        scope,
        frame,
        press,
        "MouseEvent",
        "mouseup",
        mouse(&geometry, x, y, 0, 1, (0.0, 0.0)),
        true,
    );
    // The last event always lands on the control itself, not on a label
    // standing over it, so a click listener on the button or checkbox hears it.
    fire(
        scope,
        frame,
        target,
        "PointerEvent",
        "click",
        mouse(&geometry, x, y, 0, 1, (0.0, 0.0)),
        true,
    );
    // The press's default action: a checkbox flips and reports it. Without
    // this a control reading `checked` or a delegated `change` never moved.
    activate_checkbox(scope, frame, target);
    host::log("prompt pressed");
    true
}
fn start_navigation(
    method: &str,
    url: String,
    body: Option<Vec<u8>>,
    referrer: Option<String>,
    label: &'static str,
) {
    with(|host| {
        host.misc.insert(
            "final-navigation",
            Box::new(Navigation {
                url: url.clone(),
                status: None,
                protocol: String::new(),
                body: Vec::new(),
                headers: Vec::new(),
            }),
        )
    });
    let request = Request {
        method: method.into(),
        url,
        headers: Vec::new(),
        body,
        context: label,
        kind: "document",
        referrer,
    };
    net::send_following(
        request,
        Box::new(move |_scope, response| {
            with(|host| {
                if let Some(navigation) = host
                    .misc
                    .get_mut("final-navigation")
                    .and_then(|value| value.downcast_mut::<Navigation>())
                {
                    match response {
                        Ok(response) => {
                            navigation.status = Some(response.status);
                            navigation.protocol = response.protocol;
                            navigation.url = response.url;
                            navigation.headers = response.headers;
                            navigation.body = response.body;
                        }
                        Err(_) => navigation.status = Some(0),
                    }
                }
            });
        }),
    );
}

/// Follows a script-driven navigation of the challenge page itself, the way challenges that reload instead of submitting a form finish.
pub fn navigate_page(realm: RealmId, url: &str) {
    let page = with(|host| {
        host.realms
            .get(realm as usize)
            .map(|realm| realm.kind == host::RealmKind::Page)
            .unwrap_or(false)
    });
    if !page || with(|host| host.misc.contains_key("final-navigation")) {
        return;
    }
    let referrer = with(|host| host.realms[realm as usize].url.clone());
    let label = with(|host| host.realms[realm as usize].label);
    host::log(format!(
        "following navigation {}",
        &url[..url.floor_char_boundary(110)]
    ));
    start_navigation("GET", url.to_string(), None, Some(referrer), label);
}

pub fn submit_form<'s>(scope: &mut v8::PinScope<'s, '_>, form: NodeId) {
    let _ = scope;
    let Some(realm) = crate::impls::scripts::realm_of_node(form) else {
        return;
    };
    let (fields, method, action, doc_url) = dom(|dom| {
        let mut fields = Vec::new();
        for id in dom.descendants(form) {
            let Some(element) = dom.node(id).element() else {
                continue;
            };
            if !matches!(
                element.local.as_str(),
                "input" | "textarea" | "select" | "button"
            ) {
                continue;
            }
            let Some(name) = dom.attr(id, "name").filter(|name| !name.is_empty()) else {
                continue;
            };
            if dom.attr(id, "disabled").is_some() {
                continue;
            }
            let kind = dom
                .attr(id, "type")
                .map(|kind| kind.to_ascii_lowercase())
                .unwrap_or_default();
            if matches!(kind.as_str(), "checkbox" | "radio")
                && !element
                    .checked
                    .unwrap_or_else(|| dom.attr(id, "checked").is_some())
            {
                continue;
            }
            if matches!(kind.as_str(), "submit" | "button" | "reset" | "image")
                || element.local == "button"
            {
                continue;
            }
            let value = element.value.clone().unwrap_or_else(|| {
                if element.local == "textarea" {
                    dom.child_text(id)
                } else {
                    dom.attr(id, "value").unwrap_or("").to_string()
                }
            });
            fields.push((name.to_string(), value));
        }
        let method = dom
            .attr(form, "method")
            .map(|method| method.to_ascii_uppercase())
            .filter(|method| method == "POST")
            .unwrap_or_else(|| "GET".into());
        let doc_url = dom.doc_data(dom.node(form).doc).url.clone();
        let action = dom
            .attr(form, "action")
            .filter(|action| !action.is_empty())
            .map(|action| crate::impls::location::resolve_url(&doc_url, action))
            .unwrap_or_else(|| doc_url.clone());
        (fields, method, action, doc_url)
    });
    let body = url::form_urlencoded::Serializer::new(String::new())
        .extend_pairs(fields.iter())
        .finish();
    host::log(format!(
        "form submitted {method} {}",
        &action[..action.floor_char_boundary(110)]
    ));
    let label = with(|host| host.realms[realm as usize].label);
    let url = if method == "GET" {
        format!("{}?{}", action.split('?').next().unwrap_or(&action), body)
    } else {
        action.clone()
    };
    start_navigation(
        &method,
        url,
        if method == "GET" {
            None
        } else {
            Some(body.into_bytes())
        },
        Some(doc_url),
        label,
    );
}

pub fn navigation_done() -> Option<Navigated> {
    with(|host| {
        let navigation = host
            .misc
            .get("final-navigation")?
            .downcast_ref::<Navigation>()?;
        Some(Navigated {
            status: navigation.status?,
            protocol: navigation.protocol.clone(),
            url: navigation.url.clone(),
            headers: navigation.headers.clone(),
            body: navigation.body.clone(),
        })
    })
}
