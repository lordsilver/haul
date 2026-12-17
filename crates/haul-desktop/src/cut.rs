//! The CutCaptcha widget on a page being passed: a checkbox that most
//! visits pass by ticking it, or without even that, and a jigsaw for the
//! visits its service doubts ([`haul_core::jigsaw`]). filecrypt.cc puts it
//! in front of a container once an address has read a few.
//!
//! The widget lives in closed shadow roots, which a page's scripts cannot
//! look into and DevTools can: its parts are found by their classes in
//! the document as DevTools gives it, and pressed and dragged with the
//! mouse events a person's hand makes.
//!
//! The service tells the widget, a second after the page loads, whether
//! this visit passes with no click ([`Heard`]). In turn: leave a widget
//! that passes by itself alone; tick the checkbox of one that does not, at
//! once, with whatever frame an advert laid over it out of the way (the
//! widget's proof of work, some seconds long, starts with the tick); when
//! the jigsaw opens, read its picture and pieces from the widget, and drag
//! each piece to the hole it came from when the solver is sure, or ask the
//! widget for another picture when it is not.

use std::{
    collections::HashSet,
    time::{Duration, Instant},
};

use haul_cdp::{CdpEvent, CdpSession, probe};
use haul_core::{
    jigsaw::{self, made_up::Dice},
    pass_ends::PageEnd,
};
use serde_json::{Value, json};

/// What the pass has done with the page's widget so far.
#[derive(Default)]
pub struct Widget {
    /// When the widget was first seen waiting for its answer.
    seen: Option<Instant>,
    /// When a widget that had not started was brought into view, once.
    shown: Option<Instant>,
    /// It had still not started when last looked at.
    unstarted: bool,
    /// The last thing done to it, and when.
    acted: Option<Instant>,
    /// It is left alone until then: its answer to the last thing done
    /// comes first.
    rests: Option<Instant>,
    ticks: u32,
    refreshed: bool,
    answered: bool,
    reloads: u32,
    verifies: u32,
    /// Times the page did not answer the pointer: after a few the widget
    /// is left alone.
    stalls: u32,
    /// Still showing only the original checkbox after its last attempt.
    idle: bool,
    /// Its jigsaw wants an answer and gets no more of them: the last one
    /// came to nothing, or no other picture is asked for.
    spent: bool,
}

/// The widget passes by itself within this, when it is going to and its
/// service's word on that was not heard.
const BY_ITSELF: Duration = Duration::from_secs(6);
/// A widget whose service said it wants its checkbox ticked is ticked this
/// long after it shows, as soon as a person finds the box.
const TOLD_TO_TICK: Duration = Duration::from_millis(1500);
/// A widget whose service said it passes by itself has this long to: its
/// proof of work takes a few seconds, now and then many.
const TOLD_IT_PASSES: Duration = Duration::from_secs(25);
/// After a tick the jigsaw is looked for this often: it opens once the
/// widget's proof of work is done.
const AFTER_TICK: Duration = Duration::from_secs(1);
/// After anything else done to the widget: its answer comes first.
const EVERY: Duration = Duration::from_millis(2500);
/// The checkbox is ticked again after this long without a jigsaw or an
/// answer, once.
const TICK_AGAIN: Duration = Duration::from_secs(15);
const TICKS: u32 = 2;
/// A widget brought into view to start has by now, or will not.
const STARTS_WITHIN: Duration = Duration::from_secs(5);
/// Other pictures asked for, and answers given, at most.
const RELOADS: u32 = 5;
const VERIFIES: u32 = 3;
const STALLS: u32 = 3;

const NOT_STARTED: i64 = 1;
const WAITING: i64 = 2;

/// What the widget's service told it of this visit, heard on the network
/// as the browser got it: the answer to the widget's `/v1/challenge`,
/// `{"data": {"auto": …}}`. The page cannot tell it is listened to.
#[derive(Debug, Default)]
pub struct Heard {
    /// The request whose answer says it.
    request: Option<String>,
    loader: Option<String>,
    pub limited: Option<u64>,
    /// Whether the widget passes with no click, once heard.
    pub by_itself: Option<bool>,
}

impl Heard {
    pub fn navigate(&mut self, frame: &Value) {
        *self = Self {
            loader: frame["loaderId"].as_str().map(String::from),
            ..Self::default()
        };
    }

    /// Whether `url` is where the widget asks its service about the visit.
    fn asks_service(url: &str) -> bool {
        let path = url.split(['?', '#']).next().unwrap_or(url);
        path.contains("cutcaptcha") && path.ends_with("/v1/challenge")
    }

    /// A network event of the page: the request whose answer's body is to
    /// be asked for, when the service's answer has all come.
    pub fn finished_event(&mut self, event: &CdpEvent) -> Option<String> {
        let p = &event.params;
        if event.method == "Network.responseReceived"
            && matches!(p["type"].as_str(), Some("Fetch" | "XHR"))
            && self.loader.is_some()
            && self.loader.as_deref() == p["loaderId"].as_str()
            && let Some(url) = p["response"]["url"].as_str()
            && url.split('?').next() == Some("https://api.cutcaptcha.net/v1/pow")
        {
            let response = &p["response"];
            if response["status"].as_f64() == Some(429.0) {
                self.limited = Some(haul_core::hosts::page_retry_after(
                    super::retry_after_of(response),
                    90,
                ));
            } else if response["status"].as_f64() == Some(200.0) {
                self.limited = None;
            }
        }
        match event.method.as_str() {
            "Network.responseReceived"
                if p["type"].as_str() != Some("Preflight")
                    && p["response"]["url"]
                        .as_str()
                        .is_some_and(Self::asks_service) =>
            {
                // A new visit's answer: the last one's no longer holds.
                self.by_itself = None;
                self.request = p["requestId"].as_str().map(str::to_string);
                None
            }
            "Network.loadingFinished"
                if self.request.is_some() && p["requestId"].as_str() == self.request.as_deref() =>
            {
                self.request.take()
            }
            _ => None,
        }
    }

    /// Records the body returned by `Network.getResponseBody` for the
    /// widget's `/v1/challenge` answer.
    pub fn record_body(&mut self, body: &str) {
        self.by_itself = serde_json::from_str::<Value>(body)
            .ok()
            .and_then(|said| said["data"]["auto"].as_bool());
    }
}

/// Lets clicks through the topmost thing at `X`, `Y` when it is not the
/// widget's: an advert's frame or layer, laid over the widget to take the
/// click meant for it. Whether it did.
const UNCOVER: &str = r"((x, y) => {
  const over = document.elementFromPoint(x, y);
  if (!over || over === document.documentElement || over === document.body) return false;
  over.style.setProperty('pointer-events', 'none', 'important');
  return true;
})(X, Y)";

/// A box on the page: left, top, width, height.
type Area = (f64, f64, f64, f64);

/// The widget's parts as the document holds them.
#[derive(Debug, Default, PartialEq)]
pub struct Seen {
    /// The checkbox, by its node.
    pub checkbox: Option<i64>,
    /// The jigsaw, when it is open.
    pub jigsaw: Option<Jigsaw>,
    /// Every node of the widget, by DevTools' lasting number for it: what
    /// its shadow roots hold, and their hosts.
    pub nodes: HashSet<i64>,
}

#[derive(Debug, Default, PartialEq)]
pub struct Jigsaw {
    pub stage: i64,
    pub verify: i64,
    pub reload: i64,
    /// The picture's `data:` address and the width it is drawn at.
    pub picture: String,
    pub width: f32,
    pub pieces: Vec<PieceSeen>,
}

/// A piece: its image's `data:` address, and where its box sits in the
/// stage, in the page's pixels.
#[derive(Debug, Default, PartialEq)]
pub struct PieceSeen {
    pub image: String,
    pub left: f32,
    pub top: f32,
    pub width: f32,
    pub height: f32,
}

fn attribute<'a>(node: &'a Value, name: &str) -> Option<&'a str> {
    let all = node["attributes"].as_array()?;
    all.chunks(2)
        .find(|pair| pair[0].as_str() == Some(name))
        .and_then(|pair| pair.get(1)?.as_str())
}

fn has_class(node: &Value, class: &str) -> bool {
    attribute(node, "class").is_some_and(|c| c.split_whitespace().any(|c| c == class))
}

/// Every node under `node` with class `class`, through shadow roots and
/// frames, in the document's order.
fn with_class<'a>(node: &'a Value, class: &str, found: &mut Vec<&'a Value>) {
    if has_class(node, class) {
        found.push(node);
    }
    for key in ["children", "shadowRoots"] {
        for child in node[key].as_array().into_iter().flatten() {
            with_class(child, class, found);
        }
    }
    if node["contentDocument"].is_object() {
        with_class(&node["contentDocument"], class, found);
    }
}

fn first<'a>(node: &'a Value, class: &str) -> Option<&'a Value> {
    let mut found = Vec::new();
    with_class(node, class, &mut found);
    found.first().copied()
}

/// The pixels `key` is set to in a `style` attribute.
fn pixels(style: &str, key: &str) -> Option<f32> {
    style.split(';').find_map(|part| {
        let (name, value) = part.split_once(':')?;
        (name.trim() == key).then(|| value.trim().trim_end_matches("px").parse().ok())?
    })
}

/// A piece may be positioned by a translation from the stage origin.
fn position(style: &str) -> Option<(f32, f32)> {
    let translation = style.split(';').find_map(|part| {
        let (key, value) = part.split_once(':')?;
        (key.trim() == "transform").then_some(value.trim())
    });
    let x = pixels(style, "left");
    let y = pixels(style, "top");
    match translation {
        None | Some("none") => Some((x?, y?)),
        Some(value) => {
            let mut args = value
                .strip_prefix("translate3d(")?
                .strip_suffix(')')?
                .split(',');
            let mut offset = || args.next()?.trim().strip_suffix("px")?.parse::<f32>().ok();
            Some((
                x.unwrap_or_default() + offset()?,
                y.unwrap_or_default() + offset()?,
            ))
        }
    }
}

/// Every node under `node`, itself included, into `nodes`.
fn all_under(node: &Value, nodes: &mut HashSet<i64>) {
    nodes.extend(node["backendNodeId"].as_i64());
    for key in ["children", "shadowRoots"] {
        for child in node[key].as_array().into_iter().flatten() {
            all_under(child, nodes);
        }
    }
}

/// The hosts of the widget's shadow roots under `node` (those that hold
/// its checkbox or its jigsaw), with all they hold, into `nodes`.
fn widget_nodes(node: &Value, nodes: &mut HashSet<i64>) {
    let roots = node["shadowRoots"].as_array().into_iter().flatten();
    if roots
        .clone()
        .any(|r| first(r, "cc").is_some() || first(r, "ccm").is_some())
    {
        all_under(node, nodes);
        return;
    }
    for child in node["children"]
        .as_array()
        .into_iter()
        .flatten()
        .chain(roots)
    {
        widget_nodes(child, nodes);
    }
}

/// The widget in `document` (DevTools' `DOM.getDocument`, pierced).
pub fn seen(document: &Value) -> Seen {
    let root = &document["root"];
    let mut nodes = HashSet::new();
    widget_nodes(root, &mut nodes);
    let checkbox = first(root, "cc__box").and_then(|n| n["nodeId"].as_i64());
    let jigsaw = (|| {
        let stage = first(root, "ccm__stage")?;
        let picture = first(stage, "ccm__pic")?;
        let mut boxes = Vec::new();
        with_class(stage, "ccm__piece", &mut boxes);
        let mut pieces = Vec::new();
        for piece in boxes {
            let style = attribute(piece, "style")?;
            let image = piece["children"]
                .as_array()?
                .iter()
                .find(|c| c["nodeName"].as_str() == Some("IMG"))?;
            let (left, top) = position(style)?;
            pieces.push(PieceSeen {
                image: attribute(image, "src")?.to_string(),
                left,
                top,
                width: pixels(style, "width")?,
                height: pixels(style, "height")?,
            });
        }
        Some(Jigsaw {
            stage: stage["nodeId"].as_i64()?,
            verify: first(root, "ccm__go")?["nodeId"].as_i64()?,
            reload: first(root, "ccm__re")?["nodeId"].as_i64()?,
            picture: attribute(picture, "src")?.to_string(),
            width: attribute(picture, "width")?.parse().ok()?,
            pieces,
        })
    })();
    Seen {
        checkbox,
        jigsaw,
        nodes,
    }
}

// Keep the answer itself, form values and request URLs out of diagnostics.
async fn snapshot(session: &mut CdpSession) -> Value {
    session.evaluate_apart(r#"(() => {
        const field = document.querySelector('.cutcaptcha [name=cutcaptcha-response]');
        const requests = performance.getEntriesByType('resource')
            .filter(r => ['fetch','xmlhttprequest'].includes(r.initiatorType))
            .slice(-8).map(r => ({kind:r.initiatorType, status:r.responseStatus,
                widget:r.name.includes('cutcaptcha')}));
        return {answered: field ? !!field.value : null, form: field?.form?.method ?? null, requests};
    })()"#).await.unwrap_or_default()
}

impl Widget {
    /// The time a widget being answered adds to its pass.
    pub fn takes(&self) -> Duration {
        if self.seen.is_some() && !self.idle && self.stalls < STALLS {
            Duration::from_secs(75)
        } else {
            Duration::ZERO
        }
    }

    /// Whether the widget is on the page without its answer, as last seen,
    /// or was just brought into view to start: the pass leaves the page
    /// alone meanwhile.
    pub fn waits(&self) -> bool {
        self.seen.is_some()
            || self.unstarted && self.shown.is_some_and(|at| at.elapsed() < STARTS_WITHIN)
    }

    /// One turn with the page's widget, when it has one that still waits:
    /// what was done, for the signals.
    pub async fn step(&mut self, session: &mut CdpSession, heard: &Heard) -> Option<Value> {
        let now = Instant::now();
        if self.stalls >= STALLS || self.rests.is_some_and(|until| now < until) {
            return None;
        }
        let Some(widget_id) = probe::query_selector(session, ".cutcaptcha").await.ok()? else {
            self.unstarted = false;
            self.answered = false;
            self.seen = None;
            self.idle = false;
            return None;
        };
        let waits = match probe::query_selector_in(session, widget_id, "[name=cutcaptcha-response]")
            .await
            .ok()?
        {
            None => NOT_STARTED,
            Some(answer_id) => {
                if probe::live_value(session, answer_id)
                    .await
                    .unwrap_or_default()
                    .is_empty()
                {
                    WAITING
                } else {
                    0
                }
            }
        };
        self.answered = waits == 0;
        // An answer may be submitted asynchronously. Give it the same grace
        // period as a tick before refreshing the still-answered document.
        if self.answered && !self.refreshed && self.retry_due(now) {
            let evidence = snapshot(session).await;
            if evidence["answered"] == true {
                self.refreshed = true;
                self.seen = None;
                self.rests = Some(now + AFTER_TICK);
                let ok = session.call("Page.reload", json!({})).await.is_ok();
                return Some(json!({"step":"reload", "ok":ok, "before":evidence}));
            }
        }
        self.unstarted = waits == NOT_STARTED;
        self.spent = false;
        let newly_seen = match waits {
            NOT_STARTED => {
                let first = self.shown.is_none();
                self.shown.get_or_insert(now);
                first
            }
            WAITING => self.seen.is_none(),
            _ => false,
        };
        if newly_seen {
            let _ = probe::scroll_into_view(session, widget_id).await;
        }
        if waits != WAITING {
            self.seen = None;
            self.idle = false;
            return None;
        }
        let since = *self.seen.get_or_insert(now);
        // The service has had the time to take the last answer.
        if self.verifies >= VERIFIES && self.retry_due(now) {
            self.spent = true;
            return None;
        }
        // Before its first tick the widget is left to pass by itself, for
        // as long as its service's word on that says.
        let said = heard.by_itself;
        let patience = match said {
            Some(false) => TOLD_TO_TICK,
            Some(true) => TOLD_IT_PASSES,
            None => BY_ITSELF,
        };
        if self.ticks == 0 && now.duration_since(since) < patience {
            return None;
        }
        let document = session
            .call("DOM.getDocument", json!({ "depth": -1, "pierce": true }))
            .await
            .ok()?;
        let seen = seen(&document);
        // Keep the extra time for an active puzzle. A checkbox that has
        // exhausted both attempts without changing gets a final response
        // interval, then the ordinary page timeout applies.
        self.idle = seen.checkbox.is_some()
            && seen.jigsaw.is_none()
            && self.ticks >= TICKS
            && self.acted.is_some_and(|at| at.elapsed() >= TICK_AGAIN);
        let mut dice = Dice::new(now.elapsed().as_nanos() as u64 ^ 0x51ed);
        let did = match &seen.jigsaw {
            Some(jigsaw) => self.answer(session, &mut dice, jigsaw, &seen.nodes).await,
            None if first(&document["root"], "ccm__stage").is_some() => Ok(None),
            None => self.tick(session, &mut dice, &seen).await,
        };
        let (rest, done) = match did {
            // Nothing to do yet (the jigsaw has not opened, its pictures
            // are still coming): looked at again shortly.
            Ok(None) => {
                self.rests = Some(Instant::now() + AFTER_TICK);
                return None;
            }
            Ok(Some(mut done)) => {
                let ticked = done["step"] == "checkbox";
                if ticked {
                    done["passes_by_itself"] = json!(said);
                    done["after_ms"] = json!(now.duration_since(since).as_millis() as u64);
                }
                (if ticked { AFTER_TICK } else { EVERY }, done)
            }
            // The page did not take the pointer (frozen, or something in
            // the way that would not move): later, and not for ever.
            Err(why) => {
                self.stalls += 1;
                (EVERY, json!({ "step": "stalled", "why": why }))
            }
        };
        let at = Instant::now();
        self.acted = Some(at);
        self.rests = Some(at + rest);
        Some(done)
    }

    fn retry_due(&self, now: Instant) -> bool {
        self.ticks > 0
            && self
                .acted
                .is_some_and(|at| now.duration_since(at) >= TICK_AGAIN)
    }

    /// Whether the widget will not be answered in this pass: more time on
    /// its page changes nothing.
    pub fn spent(&self) -> bool {
        self.spent
    }

    /// What the widget kept the page from, when the pass ends with it
    /// still there after a tick.
    pub fn end(&self) -> Option<PageEnd> {
        if self.ticks == 0 {
            None
        } else if self.seen.is_some() && self.verifies + self.reloads > 0 {
            Some(PageEnd::Jigsaw)
        } else if self.seen.is_some() || self.answered || self.refreshed {
            Some(PageEnd::CutCaptcha)
        } else {
            None
        }
    }

    /// The checkbox ticked, when its turn has come.
    async fn tick(
        &mut self,
        session: &mut CdpSession,
        dice: &mut Dice,
        seen: &Seen,
    ) -> Result<Option<Value>, String> {
        let again = self.acted.is_none_or(|at| at.elapsed() >= TICK_AGAIN);
        let Some(checkbox) = seen.checkbox.filter(|_| self.ticks < TICKS && again) else {
            return Ok(None);
        };
        let before = if self.ticks > 0 {
            let evidence = snapshot(session).await;
            if evidence["answered"] == true {
                return Ok(None);
            }
            Some(evidence)
        } else {
            None
        };
        let (x, y, _, h) = area(session, checkbox).await?;
        press(session, dice, (x + 30.0, y + h / 2.0), &seen.nodes).await?;
        self.ticks += 1;
        Ok(Some(
            json!({ "step": "checkbox", "try": self.ticks, "before": before }),
        ))
    }

    /// The open jigsaw: its pieces dragged home and Verify pressed, or
    /// another picture asked for.
    async fn answer(
        &mut self,
        session: &CdpSession,
        dice: &mut Dice,
        jigsaw: &Jigsaw,
        widget: &HashSet<i64>,
    ) -> Result<Option<Value>, String> {
        if jigsaw.pieces.is_empty() || self.verifies >= VERIFIES {
            return Ok(None);
        }
        let read = || -> Option<jigsaw::Puzzle> {
            Some(jigsaw::Puzzle {
                picture: jigsaw::data_uri(&jigsaw.picture)?,
                width: jigsaw.width,
                pieces: jigsaw
                    .pieces
                    .iter()
                    .map(|p| {
                        Some(jigsaw::Piece {
                            image: jigsaw::data_uri(&p.image)?,
                            width: p.width,
                        })
                    })
                    .collect::<Option<_>>()?,
            })
        };
        // Its pictures are still coming.
        let Some(puzzle) = read() else {
            return Ok(None);
        };
        let began = Instant::now();
        let answer = jigsaw::solve(&puzzle);
        let took = began.elapsed().as_millis() as u64;
        let placed = match answer {
            Ok(jigsaw::Answer::Sure(placed)) => placed,
            Ok(jigsaw::Answer::Unsure(why)) | Err(why) => {
                if self.reloads >= RELOADS {
                    self.spent = true;
                    return Ok(None);
                }
                let (x, y, w, h) = area(session, jigsaw.reload).await?;
                press(session, dice, (x + w / 2.0, y + h / 2.0), widget).await?;
                self.reloads += 1;
                return Ok(Some(
                    json!({ "step": "another picture", "why": why, "solver_ms": took }),
                ));
            }
        };
        let (stage_x, stage_y, _, _) = area(session, jigsaw.stage).await?;
        for put in &placed {
            let piece = jigsaw
                .pieces
                .get(put.piece)
                .ok_or("a piece the jigsaw does not have")?;
            let from = (
                stage_x + f64::from(piece.left + piece.width / 2.0),
                stage_y + f64::from(piece.top + piece.height / 2.0),
            );
            let to = (
                from.0 + f64::from(put.left - piece.left),
                from.1 + f64::from(put.top - piece.top),
            );
            drag(session, dice, from, to, widget).await?;
        }
        let (x, y, w, h) = area(session, jigsaw.verify).await?;
        press(session, dice, (x + w / 2.0, y + h / 2.0), widget).await?;
        self.verifies += 1;
        Ok(Some(json!({
            "step": "jigsaw",
            "try": self.verifies,
            "pieces": placed.len(),
            "fit": placed.iter().map(|p| (p.fit * 100.0).round() / 100.0).collect::<Vec<_>>(),
            "solver_ms": took,
        })))
    }
}

/// Where node `node` is drawn on the page.
async fn area(session: &CdpSession, node: i64) -> Result<Area, String> {
    let model = session
        .call("DOM.getBoxModel", json!({ "nodeId": node }))
        .await?;
    let q: Vec<f64> = model["model"]["border"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_f64)
        .collect();
    if q.len() == 8 {
        Ok((q[0], q[1], q[2] - q[0], q[5] - q[1]))
    } else {
        Err("a part of the widget is not drawn".into())
    }
}

/// Makes sure a click at `x`, `y` lands on the widget: whatever lies over
/// it there (an advert's frame or layer) is made to let clicks through,
/// and with something still in the way nothing is clicked.
async fn clear_way(
    session: &CdpSession,
    (x, y): (f64, f64),
    widget: &HashSet<i64>,
) -> Result<(), String> {
    // DevTools is asked what lies at a place in the document, and the
    // widget's parts are measured in the window: on a page scrolled down
    // the two differ by how far.
    let metrics = session.call("Page.getLayoutMetrics", json!({})).await?;
    let scrolled = |axis: &str| metrics["cssVisualViewport"][axis].as_f64().unwrap_or(0.0);
    let (in_x, in_y) = (
        (x + scrolled("pageX")).round() as i64,
        (y + scrolled("pageY")).round() as i64,
    );
    for _ in 0..8 {
        let at = session
            .call(
                "DOM.getNodeForLocation",
                json!({ "x": in_x, "y": in_y, "includeUserAgentShadowDOM": true }),
            )
            .await?;
        if at["backendNodeId"]
            .as_i64()
            .is_some_and(|n| widget.contains(&n))
        {
            return Ok(());
        }
        let script = UNCOVER
            .replace('X', &x.to_string())
            .replace('Y', &y.to_string());
        let moved = session
            .call(
                "Runtime.evaluate",
                json!({ "expression": script, "returnByValue": true }),
            )
            .await?;
        if moved["result"]["value"].as_bool() != Some(true) {
            break;
        }
    }
    Err("something lies over the widget".into())
}

async fn mouse(
    session: &CdpSession,
    kind: &str,
    (x, y): (f64, f64),
    held: bool,
) -> Result<(), String> {
    let pressing = kind != "mouseMoved";
    session
        .call(
            "Input.dispatchMouseEvent",
            json!({
                "type": kind,
                "x": x,
                "y": y,
                "button": if pressing || held { "left" } else { "none" },
                "buttons": i32::from(held),
                "clickCount": i32::from(pressing),
            }),
        )
        .await
        .map(|_| ())
}

async fn rest(dice: &mut Dice, from_ms: f32, to_ms: f32) {
    tokio::time::sleep(Duration::from_millis(dice.between(from_ms, to_ms) as u64)).await;
}

/// The pointer comes to `at` from a little way off, and clicks, once the
/// way to the widget there is clear.
async fn press(
    session: &CdpSession,
    dice: &mut Dice,
    at: (f64, f64),
    widget: &HashSet<i64>,
) -> Result<(), String> {
    clear_way(session, at, widget).await?;
    let from = (
        at.0 + f64::from(dice.between(40.0, 140.0)),
        at.1 + f64::from(dice.between(20.0, 70.0)),
    );
    glide(session, dice, from, at, false).await?;
    rest(dice, 80.0, 180.0).await;
    mouse(session, "mousePressed", at, true).await?;
    rest(dice, 60.0, 120.0).await;
    mouse(session, "mouseReleased", at, false).await
}

/// The pointer moves from `from` to `to` as a hand does: slow at both
/// ends, along a slight bow, never quite steady.
async fn glide(
    session: &CdpSession,
    dice: &mut Dice,
    from: (f64, f64),
    to: (f64, f64),
    held: bool,
) -> Result<(), String> {
    let steps = dice.between(16.0, 26.0) as u32;
    let bow = f64::from(dice.between(-16.0, 16.0));
    for step in 1..=steps {
        let t = f64::from(step) / f64::from(steps);
        let eased = t * t * (3.0 - 2.0 * t);
        let arc = (std::f64::consts::PI * t).sin() * bow;
        let mut at = (
            from.0 + (to.0 - from.0) * eased + arc * 0.3 + f64::from(dice.between(-0.6, 0.6)),
            from.1 + (to.1 - from.1) * eased + arc + f64::from(dice.between(-0.6, 0.6)),
        );
        if step == steps {
            at = to;
        }
        mouse(session, "mouseMoved", at, held).await?;
        rest(dice, 10.0, 30.0).await;
    }
    Ok(())
}

/// A piece taken at `from` and let go at `to`, once the way to it is
/// clear.
async fn drag(
    session: &CdpSession,
    dice: &mut Dice,
    from: (f64, f64),
    to: (f64, f64),
    widget: &HashSet<i64>,
) -> Result<(), String> {
    clear_way(session, from, widget).await?;
    let near = (
        from.0 - f64::from(dice.between(20.0, 60.0)),
        from.1 + f64::from(dice.between(15.0, 40.0)),
    );
    glide(session, dice, near, from, false).await?;
    rest(dice, 90.0, 200.0).await;
    mouse(session, "mousePressed", from, true).await?;
    rest(dice, 80.0, 160.0).await;
    glide(session, dice, from, to, true).await?;
    rest(dice, 120.0, 260.0).await;
    mouse(session, "mouseReleased", to, false).await?;
    rest(dice, 250.0, 500.0).await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn node(id: i64, name: &str, attributes: &[&str], children: Vec<Value>) -> Value {
        json!({ "nodeId": id, "nodeName": name, "attributes": attributes, "children": children })
    }

    /// The widget's parts are found through its closed shadow roots, and a
    /// piece's place is read from its style.
    #[test]
    fn translated_pieces_keep_fractional_offsets() {
        assert_eq!(
            super::position("transform: translate3d(20.5px, 310.25px, 0px); width: 80px"),
            Some((20.5, 310.25))
        );
        assert_eq!(
            super::position("transform: translate3d(50%, 10px, 0px)"),
            None
        );
    }

    #[test]
    fn the_widget_is_read_from_the_document() {
        let piece = node(
            7,
            "DIV",
            &[
                "class",
                "ccm__piece",
                "style",
                "left: 27.25px; top: 341.75px; width: 130.9px; height: 130.9px;",
            ],
            vec![node(
                8,
                "IMG",
                &["src", "data:image/png;base64,AAEC"],
                vec![],
            )],
        );
        let stage = node(
            4,
            "DIV",
            &["class", "ccm__stage"],
            vec![
                node(
                    5,
                    "IMG",
                    &[
                        "class",
                        "ccm__pic",
                        "src",
                        "data:image/jpeg;base64,AAEC",
                        "width",
                        "480",
                    ],
                    vec![],
                ),
                piece,
            ],
        );
        let modal = json!({ "nodeId": 3, "nodeName": "DIV", "attributes": [], "shadowRoots": [node(
            9, "#document-fragment", &[], vec![
                stage,
                node(10, "BUTTON", &["class", "ccm__btn ccm__re"], vec![]),
                node(11, "BUTTON", &["class", "ccm__btn ccm__go"], vec![]),
            ],
        )] });
        let host = json!({ "nodeId": 2, "nodeName": "DIV", "attributes": [], "shadowRoots": [node(
            12, "#document-fragment", &[], vec![node(13, "DIV", &["class", "cc__box"], vec![])],
        )] });
        let document = json!({ "root": node(1, "#document", &[], vec![host, modal]) });
        let seen = seen(&document);
        assert_eq!(seen.checkbox, Some(13));
        assert!(
            seen.nodes.is_empty(),
            "no lasting numbers in this made-up document"
        );
        let jigsaw = seen.jigsaw.expect("the open jigsaw");
        assert_eq!((jigsaw.stage, jigsaw.verify, jigsaw.reload), (4, 11, 10));
        assert_eq!(jigsaw.width, 480.0);
        assert_eq!(
            jigsaw.pieces,
            [PieceSeen {
                image: "data:image/png;base64,AAEC".into(),
                left: 27.25,
                top: 341.75,
                width: 130.9,
                height: 130.9,
            }]
        );
        // Before the jigsaw opens, only the checkbox.
        let document = json!({ "root": node(1, "#document", &[], vec![]) });
        assert_eq!(super::seen(&document), Seen::default());
    }

    /// A pass that ends with the widget still there says which part of it
    /// was in the way.
    #[test]
    fn the_end_names_the_part_that_was_not_passed() {
        let mut widget = Widget::default();
        assert_eq!(widget.end(), None, "never ticked");
        widget.ticks = 1;
        assert_eq!(widget.end(), None, "gone after its tick");
        widget.seen = Some(Instant::now());
        assert_eq!(widget.end(), Some(PageEnd::CutCaptcha));
        widget.verifies = 1;
        assert_eq!(widget.end(), Some(PageEnd::Jigsaw));
        // Its answer taken, the page is what did not go on.
        widget.seen = None;
        widget.answered = true;
        assert_eq!(widget.end(), Some(PageEnd::CutCaptcha));
    }

    #[test]
    fn only_a_current_proof_request_can_show_a_rate_limit() {
        let mut heard = Heard::default();
        heard.navigate(&json!({"loaderId":"first"}));
        let event = |loader: &str, status: u16| CdpEvent {
            method: "Network.responseReceived".into(),
            params: json!({"type":"Fetch","loaderId":loader,"response":{"status":status,
                "url":"https://api.cutcaptcha.net/v1/pow","headers":{"Retry-After":"120"}}}),
            session_id: None,
        };
        heard.finished_event(&event("other", 429));
        assert_eq!(heard.limited, None);
        heard.finished_event(&event("first", 429));
        assert_eq!(heard.limited, Some(120));
        heard.finished_event(&event("first", 200));
        assert_eq!(heard.limited, None);
        heard.finished_event(&event("first", 429));
        heard.navigate(&json!({"loaderId":"second"}));
        assert_eq!(heard.limited, None);
    }

    /// The service's word on a visit is read from the answer to the
    /// widget's question, and from nothing else the page loads.
    #[test]
    fn the_services_word_is_heard_on_the_network() {
        let got = |id: &str, kind: &str, url: &str| CdpEvent {
            method: "Network.responseReceived".into(),
            params: json!({ "requestId": id, "type": kind, "response": { "url": url } }),
            session_id: Some("s1".into()),
        };
        let done = |id: &str| CdpEvent {
            method: "Network.loadingFinished".into(),
            params: json!({ "requestId": id }),
            session_id: Some("s1".into()),
        };
        let ask = "https://api.cutcaptcha.net/v1/challenge";
        let mut heard = Heard::default();
        // Another answer of the service's, the browser's question before
        // the widget's, and another site's page are not it.
        assert_eq!(
            heard.finished_event(&got("1", "Fetch", "https://api.cutcaptcha.net/v1/session")),
            None
        );
        assert_eq!(heard.finished_event(&done("1")), None);
        assert_eq!(heard.finished_event(&got("2", "Preflight", ask)), None);
        assert_eq!(heard.finished_event(&done("2")), None);
        assert_eq!(
            heard.finished_event(&got("3", "Fetch", "https://site.example/v1/challenge")),
            None
        );
        assert_eq!(heard.finished_event(&done("3")), None);
        // The widget's question: its body is asked for once it has come.
        assert_eq!(heard.finished_event(&got("4", "Fetch", ask)), None);
        assert_eq!(heard.finished_event(&done("4")), Some("4".to_string()));
        heard.record_body(r#"{"data":{"auto":false,"pow":{"d":19}},"success":true}"#);
        assert_eq!(heard.by_itself, Some(false));
        // The next visit's answer takes its place, and an answer that says
        // nothing of it leaves the widget to the clock.
        assert_eq!(heard.finished_event(&got("5", "Fetch", ask)), None);
        assert_eq!(heard.by_itself, None);
        assert_eq!(heard.finished_event(&done("5")), Some("5".to_string()));
        heard.record_body(r#"{"data":{"auto":true}}"#);
        assert_eq!(heard.by_itself, Some(true));
        assert_eq!(heard.finished_event(&got("6", "Fetch", ask)), None);
        assert_eq!(heard.finished_event(&done("6")), Some("6".to_string()));
        heard.record_body(r#"{"success":false}"#);
        assert_eq!(heard.by_itself, None);
    }
}
