use super::util::*;
use crate::bindings::{Kind, Throw};
use crate::dom::{ObjId, RealmId};
use crate::h;
use crate::host::{self, Backing, EventData, with};
use crate::impls::Entry;
use crate::impls::device::{
    field, field_bool, field_f64, field_string, obj_value, opt_number, opt_string, property,
    random_below, reject_dom, resolve_undefined, resolve_with, string,
};

const HOST_PRIORITY: u32 = 2113937151;
const REFLEXIVE_PRIORITY: u32 = 1677729535;
const GATHERING_TIMEOUT: f64 = 9500.0;
const ICE_CHARACTERS: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

struct ScheduledCandidate {
    transport: usize,
    reflexive: bool,
    delay: f64,
}

const CANDIDATE_SCHEDULE: [ScheduledCandidate; 6] = [
    ScheduledCandidate {
        transport: 0,
        reflexive: false,
        delay: 4.0,
    },
    ScheduledCandidate {
        transport: 0,
        reflexive: true,
        delay: 6.0,
    },
    ScheduledCandidate {
        transport: 1,
        reflexive: false,
        delay: 7.0,
    },
    ScheduledCandidate {
        transport: 2,
        reflexive: false,
        delay: 8.0,
    },
    ScheduledCandidate {
        transport: 1,
        reflexive: true,
        delay: 9.0,
    },
    ScheduledCandidate {
        transport: 2,
        reflexive: true,
        delay: 10.0,
    },
];

fn recorded() -> &'static serde_json::Value {
    crate::machine::memo(crate::machine::Slot::Webrtc, || {
        serde_json::from_value(crate::machine::file("webrtc-chrome-158.json")).unwrap()
    })
}

fn illegal() -> Throw {
    Throw::Type("Illegal invocation".into())
}

fn random_ice_string(length: usize) -> String {
    (0..length)
        .map(|_| ICE_CHARACTERS[random_below(ICE_CHARACTERS.len() as u32) as usize] as char)
        .collect()
}

fn random_u32() -> u32 {
    let mut bytes = [0u8; 4];
    crate::impls::misc::random_bytes(&mut bytes);
    u32::from_be_bytes(bytes)
}

fn js_number(text: &str) -> f64 {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return 0.0;
    }
    trimmed.parse::<f64>().unwrap_or(f64::NAN)
}

struct DescriptionData {
    kind: String,
    sdp: String,
}

#[derive(Clone, Default)]
struct CandidateData {
    candidate: String,
    sdp_mid: Option<String>,
    sdp_m_line_index: Option<f64>,
    username_fragment: Option<String>,
    foundation: Option<String>,
    component: Option<&'static str>,
    protocol: Option<String>,
    priority: Option<f64>,
    address: Option<String>,
    port: Option<f64>,
    kind: Option<String>,
    tcp_type: Option<String>,
    related_address: Option<String>,
    related_port: Option<f64>,
}

fn parse_candidate(
    text: &str,
    sdp_mid: Option<String>,
    sdp_m_line_index: Option<f64>,
    username_fragment: Option<String>,
) -> CandidateData {
    let parts: Vec<&str> = text
        .strip_prefix("candidate:")
        .unwrap_or(text)
        .split(' ')
        .collect();
    let attribute = |name: &str| -> Option<String> {
        let index = parts.iter().position(|part| *part == name)?;
        parts.get(index + 1).map(|value| value.to_string())
    };
    CandidateData {
        candidate: text.to_string(),
        sdp_mid,
        sdp_m_line_index,
        username_fragment,
        foundation: parts.first().map(|part| part.to_string()),
        component: match parts.get(1) {
            Some(&"1") => Some("rtp"),
            Some(&"2") => Some("rtcp"),
            _ => None,
        },
        protocol: parts.get(2).map(|part| part.to_string()),
        priority: parts.get(3).map(|part| js_number(part)),
        address: parts.get(4).map(|part| part.to_string()),
        port: parts.get(5).map(|part| js_number(part)),
        kind: attribute("typ"),
        tcp_type: attribute("tcptype"),
        related_address: attribute("raddr"),
        related_port: attribute("rport").map(|port| js_number(&port)),
    }
}

struct ChannelData {
    label: String,
    ready_state: &'static str,
    ordered: bool,
    max_packet_life_time: Option<f64>,
    max_retransmits: Option<f64>,
    protocol: String,
    negotiated: bool,
    id: Option<f64>,
    low_threshold: f64,
    binary_type: String,
}

struct ConnectionData {
    configuration: v8::Global<v8::Value>,
    session_id: String,
    username_fragment: String,
    password: String,
    fingerprint: String,
    mdns_name: String,
    host_foundation: u32,
    reflexive_foundation: u32,
    ports: Vec<u32>,
    has_data_channel: bool,
    local: Option<(String, String)>,
    local_object: Option<ObjId>,
    signaling: &'static str,
    gathering: &'static str,
    closed: bool,
    timers: Vec<u32>,
}

fn build_offer(connection: &ConnectionData, sections: &[&str]) -> String {
    let offer = &recorded()["offer"];
    let mids = (0..sections.len())
        .map(|index| index.to_string())
        .collect::<Vec<_>>()
        .join(" ");
    let fill = |line: &str, mid: usize| -> String {
        line.replacen("{session}", &connection.session_id, 1)
            .replacen("{ufrag}", &connection.username_fragment, 1)
            .replacen("{password}", &connection.password, 1)
            .replacen("{fingerprint}", &connection.fingerprint, 1)
            .replacen("{mid}", &mid.to_string(), 1)
            .replacen("{mids}", &mids, 1)
    };
    let lines_of = |section: &str| -> Vec<String> {
        offer[section]
            .as_array()
            .map(|lines| {
                lines
                    .iter()
                    .filter_map(|line| line.as_str())
                    .map(String::from)
                    .collect()
            })
            .unwrap_or_default()
    };
    let mut lines: Vec<String> = lines_of("session")
        .iter()
        .map(|line| fill(line, 0))
        .collect();
    for (mid, section) in sections.iter().enumerate() {
        lines.extend(lines_of(section).iter().map(|line| fill(line, mid)));
    }
    format!("{}\r\n", lines.join("\r\n"))
}

fn candidate_line(connection: &ConnectionData, transport: usize, reflexive: bool) -> String {
    let port = connection.ports.get(transport).copied().unwrap_or(9);
    if reflexive {
        let exit = crate::session::current()
            .exit()
            .map(|exit| exit.address)
            .filter(|address| !address.contains(':') && address != "-");
        let fallback = crate::impls::navigator::profile().public_address.clone();
        let address = exit.unwrap_or(fallback);
        let address = address.as_str();
        return format!(
            "candidate:{} 1 udp {REFLEXIVE_PRIORITY} {address} {port} typ srflx raddr 0.0.0.0 rport 0 generation 0 ufrag {} network-cost 999",
            connection.reflexive_foundation, connection.username_fragment
        );
    }
    format!(
        "candidate:{} 1 udp {HOST_PRIORITY} {} {port} typ host generation 0 ufrag {} network-cost 999",
        connection.host_foundation, connection.mdns_name, connection.username_fragment
    )
}

fn media_line_count(sdp: &str) -> usize {
    sdp.split(['\n', '\r'])
        .filter(|line| line.starts_with("m="))
        .count()
}

h!(description_constructor(scope, args, rv) {
  let init = args.get(0);
  let kind = field(scope, init, "type").filter(|value| !value.is_null()).map(|value| value.to_rust_string_lossy(scope)).unwrap_or_default();
  let sdp = field(scope, init, "sdp").filter(|value| !value.is_null()).map(|value| value.to_rust_string_lossy(scope)).unwrap_or_default();
  host::adopt_this(scope, args.this(), Backing::Data(Box::new(DescriptionData { kind, sdp })));
  Ok(())
});

h!(description_field(scope, args, rv) {
  let name = member_name(args);
  let value = host::this_data::<DescriptionData, _>(scope, args, |data| if name == "type" { data.kind.clone() } else { data.sdp.clone() })?;
  set_str(scope, rv, &value)
});

h!(description_set_field(scope, args, rv) {
  let name = member_name(args);
  host::this_data::<DescriptionData, _>(scope, args, |_| ())?;
  let value = arg_string(scope, args, 0)?;
  host::this_data::<DescriptionData, _>(scope, args, |data| if name == "type" { data.kind = value } else { data.sdp = value })?;
  Ok(())
});

h!(description_to_json(scope, args, rv) {
  let (kind, sdp) = host::this_data::<DescriptionData, _>(scope, args, |data| (data.kind.clone(), data.sdp.clone()))?;
  let kind = string(scope, &kind);
  let sdp = string(scope, &sdp);
  rv.set(crate::impls::device::object_with(scope, &[("type", kind), ("sdp", sdp)]).into());
  Ok(())
});

h!(candidate_constructor(scope, args, rv) {
  let init = args.get(0);
  let sdp_mid = field(scope, init, "sdpMid").filter(|value| !value.is_null());
  let sdp_m_line_index = field(scope, init, "sdpMLineIndex").filter(|value| !value.is_null());
  if sdp_mid.is_none() && sdp_m_line_index.is_none() {
    return Err(Throw::Type("Failed to construct 'RTCIceCandidate': sdpMid and sdpMLineIndex are both null.".into()));
  }
  let text = field_string(scope, init, "candidate").unwrap_or_default();
  let sdp_mid = sdp_mid.map(|value| value.to_rust_string_lossy(scope));
  let sdp_m_line_index = sdp_m_line_index.map(|value| value.uint32_value(scope).unwrap_or(0) as u16 as f64);
  let username_fragment = field(scope, init, "usernameFragment").filter(|value| !value.is_null()).map(|value| value.to_rust_string_lossy(scope));
  let data = parse_candidate(&text, sdp_mid, sdp_m_line_index, username_fragment);
  host::adopt_this(scope, args.this(), Backing::Data(Box::new(data)));
  Ok(())
});

h!(candidate_field(scope, args, rv) {
  let name = member_name(args);
  let data = host::this_data::<CandidateData, _>(scope, args, |data| data.clone())?;
  let value = match name.as_str() {
    "candidate" => string(scope, &data.candidate),
    "sdpMid" => opt_string(scope, data.sdp_mid.as_deref()),
    "sdpMLineIndex" => opt_number(scope, data.sdp_m_line_index),
    "foundation" => opt_string(scope, data.foundation.as_deref()),
    "component" => opt_string(scope, data.component),
    "protocol" => opt_string(scope, data.protocol.as_deref()),
    "priority" => opt_number(scope, data.priority),
    "address" => opt_string(scope, data.address.as_deref()),
    "port" => opt_number(scope, data.port),
    "type" => opt_string(scope, data.kind.as_deref()),
    "tcpType" => opt_string(scope, data.tcp_type.as_deref()),
    "relatedAddress" => opt_string(scope, data.related_address.as_deref()),
    "relatedPort" => opt_number(scope, data.related_port),
    "usernameFragment" => opt_string(scope, data.username_fragment.as_deref()),
    _ => v8::null(scope).into(),
  };
  rv.set(value);
  Ok(())
});

h!(candidate_to_json(scope, args, rv) {
  let data = host::this_data::<CandidateData, _>(scope, args, |data| data.clone())?;
  let candidate = string(scope, &data.candidate);
  let sdp_mid = opt_string(scope, data.sdp_mid.as_deref());
  let sdp_m_line_index = opt_number(scope, data.sdp_m_line_index);
  let username_fragment = opt_string(scope, data.username_fragment.as_deref());
  rv.set(crate::impls::device::object_with(scope, &[("candidate", candidate), ("sdpMid", sdp_mid), ("sdpMLineIndex", sdp_m_line_index), ("usernameFragment", username_fragment)]).into());
  Ok(())
});

h!(ice_event_constructor(scope, args, rv) {
  if args.length() == 0 {
    return Err(Throw::Type("Failed to construct 'RTCPeerConnectionIceEvent': 1 argument required, but only 0 present.".into()));
  }
  let kind = arg_string(scope, args, 0)?;
  let init = args.get(1);
  let realm = host::realm_of_context(scope);
  let mut data = EventData::new(&kind, field_bool(scope, init, "bubbles").unwrap_or(false), field_bool(scope, init, "cancelable").unwrap_or(false), false, host::realm_now(realm));
  let candidate = field(scope, init, "candidate").unwrap_or_else(|| v8::null(scope).into());
  data.extra.insert("candidate".into(), v8::Global::new(scope, candidate));
  host::adopt_this(scope, args.this(), Backing::Event(Box::new(data)));
  Ok(())
});

h!(ice_event_candidate(scope, args, rv) {
  let id = host::this_obj(scope, args)?;
  let candidate = crate::impls::events::event_data(id, |data| data.extra.get("candidate").cloned()).ok_or_else(illegal)?;
  match candidate {
    Some(candidate) => rv.set(v8::Local::new(scope, &candidate)),
    None => rv.set_null(),
  }
  Ok(())
});

enum ChannelField {
    Text(String),
    Flag(bool),
    Number(Option<f64>),
}

h!(channel_field(scope, args, rv) {
  let name = member_name(args);
  let field = host::this_data::<ChannelData, _>(scope, args, |data| match name.as_str() {
    "label" => ChannelField::Text(data.label.clone()),
    "readyState" => ChannelField::Text(data.ready_state.to_string()),
    "protocol" => ChannelField::Text(data.protocol.clone()),
    "binaryType" => ChannelField::Text(data.binary_type.clone()),
    "ordered" => ChannelField::Flag(data.ordered),
    "negotiated" => ChannelField::Flag(data.negotiated),
    "maxPacketLifeTime" => ChannelField::Number(data.max_packet_life_time),
    "maxRetransmits" => ChannelField::Number(data.max_retransmits),
    "id" => ChannelField::Number(data.id),
    "bufferedAmountLowThreshold" => ChannelField::Number(Some(data.low_threshold)),
    _ => ChannelField::Number(Some(0.0)),
  })?;
  match field {
    ChannelField::Text(text) => rv.set(string(scope, &text)),
    ChannelField::Flag(flag) => rv.set_bool(flag),
    ChannelField::Number(value) => rv.set(opt_number(scope, value)),
  }
  Ok(())
});

h!(channel_set_threshold(scope, args, rv) {
  host::this_data::<ChannelData, _>(scope, args, |_| ())?;
  let value = arg_u32(scope, args, 0)? as f64;
  host::this_data::<ChannelData, _>(scope, args, |data| data.low_threshold = value)?;
  Ok(())
});

h!(channel_set_binary_type(scope, args, rv) {
  host::this_data::<ChannelData, _>(scope, args, |_| ())?;
  let value = arg_string(scope, args, 0)?;
  if value == "blob" || value == "arraybuffer" {
    host::this_data::<ChannelData, _>(scope, args, |data| data.binary_type = value)?;
  }
  Ok(())
});

h!(channel_close(scope, args, rv) {
  host::this_data::<ChannelData, _>(scope, args, |data| data.ready_state = "closed")?;
  Ok(())
});

h!(channel_send(scope, args, rv) {
  let state = host::this_data::<ChannelData, _>(scope, args, |data| data.ready_state)?;
  if state != "open" {
    return Err(Throw::Dom("InvalidStateError", "Failed to execute 'send' on 'RTCDataChannel': RTCDataChannel.readyState is not 'open'".into()));
  }
  Ok(())
});

fn capabilities<'s>(scope: &mut v8::PinScope<'s, '_>, kind: &str) -> v8::Local<'s, v8::Value> {
    let (codecs, extensions) = match kind {
        "audio" => ("audioCodecs", "audioHeaderExtensions"),
        "video" => ("videoCodecs", "videoHeaderExtensions"),
        _ => return v8::null(scope).into(),
    };
    let data = recorded();
    let codecs = json_to_v8(scope, &data[codecs]);
    let uris: Vec<serde_json::Value> = data[extensions]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .map(|uri| serde_json::json!({ "uri": uri }))
        .collect();
    let extensions = json_to_v8(scope, &serde_json::Value::Array(uris));
    crate::impls::device::object_with(
        scope,
        &[("codecs", codecs), ("headerExtensions", extensions)],
    )
    .into()
}

h!(get_capabilities(scope, args, rv) {
  if args.length() == 0 {
    let member = v8::Local::<v8::Integer>::try_from(args.data()).map(|data| data.value() as usize).unwrap_or(0);
    let label = crate::bindings::member_label(member);
    let owner = label.split('.').next().unwrap_or("RTCRtpSender");
    return Err(Throw::Type(format!("Failed to execute 'getCapabilities' on '{owner}': 1 argument required, but only 0 present.")));
  }
  let kind = arg_string(scope, args, 0)?;
  rv.set(capabilities(scope, &kind));
  Ok(())
});

fn connection_realm(id: ObjId) -> RealmId {
    with(|host| host.objects[id as usize].realm)
}

fn this_connection<'s, R>(
    scope: &mut v8::PinScope<'s, '_>,
    args: &v8::FunctionCallbackArguments<'s>,
    f: impl FnOnce(&mut ConnectionData) -> R,
) -> Result<R, Throw> {
    host::this_data::<ConnectionData, _>(scope, args, f)
}

fn closed_error(operation: &str) -> String {
    format!(
        "Failed to execute '{operation}' on 'RTCPeerConnection': The RTCPeerConnection's signalingState is 'closed'."
    )
}

h!(connection_constructor(scope, args, rv) {
  let configuration = if args.get(0).is_object() { args.get(0) } else { v8::Object::new(scope).into() };
  let mut session = [0u8; 8];
  crate::impls::misc::random_bytes(&mut session);
  let session_id = (u64::from_be_bytes(session) & (u64::MAX >> 1)).to_string();
  let mut fingerprint = [0u8; 32];
  crate::impls::misc::random_bytes(&mut fingerprint);
  let fingerprint = fingerprint.iter().map(|byte| format!("{byte:02X}")).collect::<Vec<_>>().join(":");
  let data = ConnectionData {
    configuration: v8::Global::new(scope, configuration),
    session_id,
    username_fragment: random_ice_string(4),
    password: random_ice_string(24),
    fingerprint,
    mdns_name: format!("{}.local", crate::impls::misc::random_uuid()),
    host_foundation: random_u32(),
    reflexive_foundation: random_u32(),
    ports: Vec::new(),
    has_data_channel: false,
    local: None,
    local_object: None,
    signaling: "stable",
    gathering: "new",
    closed: false,
    timers: Vec::new(),
  };
  host::adopt_this(scope, args.this(), Backing::Data(Box::new(data)));
  Ok(())
});

h!(create_data_channel(scope, args, rv) {
  let closed = this_connection(scope, args, |connection| connection.closed)?;
  if args.length() == 0 {
    return Err(Throw::Type("Failed to execute 'createDataChannel' on 'RTCPeerConnection': 1 argument required, but only 0 present.".into()));
  }
  if closed {
    return Err(Throw::Dom("InvalidStateError", closed_error("createDataChannel")));
  }
  let label = arg_string(scope, args, 0)?;
  let init = args.get(1);
  let negotiated = field_bool(scope, init, "negotiated").unwrap_or(false);
  let channel = ChannelData {
    label,
    ready_state: "connecting",
    ordered: field_bool(scope, init, "ordered").unwrap_or(true),
    max_packet_life_time: field_f64(scope, init, "maxPacketLifeTime"),
    max_retransmits: field_f64(scope, init, "maxRetransmits"),
    protocol: field_string(scope, init, "protocol").unwrap_or_default(),
    negotiated,
    id: if negotiated { field_f64(scope, init, "id") } else { None },
    low_threshold: 0.0,
    binary_type: "arraybuffer".into(),
  };
  this_connection(scope, args, |connection| connection.has_data_channel = true)?;
  let realm = crate::impls::window::realm_for_receiver(scope, args);
  let object = host::wrap_new(scope, Backing::Data(Box::new(channel)), realm, "RTCDataChannel");
  rv.set(object.into());
  Ok(())
});

h!(create_offer(scope, args, rv) {
  let closed = this_connection(scope, args, |connection| connection.closed)?;
  if closed {
    return reject_dom(scope, rv, "InvalidStateError", &closed_error("createOffer"));
  }
  let options = args.get(0);
  let mut sections = Vec::new();
  if options.is_object() {
    if property(scope, options, "offerToReceiveAudio").boolean_value(scope) {
      sections.push("audio");
    }
    if property(scope, options, "offerToReceiveVideo").boolean_value(scope) {
      sections.push("video");
    }
  }
  let sdp = this_connection(scope, args, |connection| {
    let mut sections = sections.clone();
    if connection.has_data_channel {
      sections.push("application");
    }
    build_offer(connection, &sections)
  })?;
  let kind = string(scope, "offer");
  let sdp = string(scope, &sdp);
  let value = crate::impls::device::object_with(scope, &[("type", kind), ("sdp", sdp)]);
  resolve_with(scope, rv, value.into())
});

h!(create_answer(scope, args, rv) {
  this_connection(scope, args, |_| ())?;
  reject_dom(scope, rv, "InvalidStateError", "Failed to execute 'createAnswer' on 'RTCPeerConnection': PeerConnection cannot create an answer in a state other than have-remote-offer or have-local-pranswer.")
});

h!(set_local_description(scope, args, rv) {
  let id = host::this_obj(scope, args)?;
  let closed = this_connection(scope, args, |connection| connection.closed)?;
  if closed {
    return reject_dom(scope, rv, "InvalidStateError", &closed_error("setLocalDescription"));
  }
  let description = args.get(0);
  let given_sdp = property(scope, description, "sdp");
  let given_sdp = if given_sdp.boolean_value(scope) { Some(given_sdp.to_rust_string_lossy(scope)) } else { None };
  let given_type = property(scope, description, "type");
  let kind = if given_type.is_null_or_undefined() { "offer".to_string() } else { given_type.to_rust_string_lossy(scope) };
  let sdp = this_connection(scope, args, |connection| {
    let sdp = given_sdp.unwrap_or_else(|| {
      let sections: Vec<&str> = if connection.has_data_channel { vec!["application"] } else { Vec::new() };
      build_offer(connection, &sections)
    });
    connection.local = Some((kind, sdp.clone()));
    connection.local_object = None;
    connection.signaling = "have-local-offer";
    sdp
  })?;
  crate::impls::events::fire(scope, id, "signalingstatechange", false, false);
  start_gathering(scope, id, media_line_count(&sdp).max(1));
  resolve_undefined(scope, rv)
});

fn connection_open(id: ObjId) -> bool {
    host::data_ref::<ConnectionData, _>(id, |connection| !connection.closed).unwrap_or(false)
}

fn fire_candidate<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    target: ObjId,
    candidate: Option<CandidateData>,
) {
    let realm = connection_realm(target);
    let value: v8::Local<v8::Value> = match candidate {
        Some(data) => host::wrap_new(
            scope,
            Backing::Data(Box::new(data)),
            realm,
            "RTCIceCandidate",
        )
        .into(),
        None => v8::null(scope).into(),
    };
    let mut data = EventData::new("icecandidate", false, false, true, host::realm_now(realm));
    data.extra
        .insert("candidate".into(), v8::Global::new(scope, value));
    let (event, _) =
        crate::impls::events::create_event(scope, realm, "RTCPeerConnectionIceEvent", data);
    crate::impls::events::dispatch(scope, target, event);
}

fn start_gathering<'s>(scope: &mut v8::PinScope<'s, '_>, target: ObjId, transports: usize) {
    let started = host::data_mut::<ConnectionData, _>(target, |connection| {
        if connection.gathering != "new" {
            return false;
        }
        connection.gathering = "gathering";
        while connection.ports.len() < transports {
            connection.ports.push(32768 + random_below(61000 - 32768));
        }
        true
    });
    if started != Some(true) {
        return;
    }
    let realm = connection_realm(target);
    let mut timers = Vec::new();
    timers.push(crate::impls::device::schedule(
        scope,
        realm,
        0.0,
        Box::new(move |scope| {
            if connection_open(target) {
                crate::impls::events::fire(scope, target, "icegatheringstatechange", false, false);
            }
        }),
    ));
    for entry in CANDIDATE_SCHEDULE
        .iter()
        .filter(|entry| entry.transport < transports)
    {
        let (transport, reflexive) = (entry.transport, entry.reflexive);
        timers.push(crate::impls::device::schedule(
            scope,
            realm,
            entry.delay,
            Box::new(move |scope| {
                if !connection_open(target) {
                    return;
                }
                let Some((line, username_fragment)) =
                    host::data_ref::<ConnectionData, _>(target, |connection| {
                        (
                            candidate_line(connection, transport, reflexive),
                            connection.username_fragment.clone(),
                        )
                    })
                else {
                    return;
                };
                let candidate = parse_candidate(
                    &line,
                    Some(transport.to_string()),
                    Some(transport as f64),
                    Some(username_fragment),
                );
                fire_candidate(scope, target, Some(candidate));
            }),
        ));
    }
    timers.push(crate::impls::device::schedule(
        scope,
        realm,
        GATHERING_TIMEOUT,
        Box::new(move |scope| {
            if !connection_open(target) {
                return;
            }
            host::data_mut::<ConnectionData, _>(target, |connection| {
                connection.gathering = "complete"
            });
            crate::impls::events::fire(scope, target, "icegatheringstatechange", false, false);
            fire_candidate(scope, target, None);
        }),
    ));
    host::data_mut::<ConnectionData, _>(target, |connection| connection.timers.extend(timers));
}

h!(set_remote_description(scope, args, rv) {
  this_connection(scope, args, |_| ())?;
  reject_dom(scope, rv, "OperationError", "Failed to execute 'setRemoteDescription' on 'RTCPeerConnection': Failed to parse SessionDescription.")
});

h!(add_ice_candidate(scope, args, rv) {
  this_connection(scope, args, |_| ())?;
  reject_dom(scope, rv, "InvalidStateError", "Failed to execute 'addIceCandidate' on 'RTCPeerConnection': The remote description was null")
});

h!(get_configuration(scope, args, rv) {
  let configuration = this_connection(scope, args, |connection| connection.configuration.clone())?;
  let source = v8::Local::new(scope, &configuration);
  let copy = v8::Object::new(scope);
  if let Some(source) = source.to_object(scope) {
    let filter = v8::GetPropertyNamesArgs { mode: v8::KeyCollectionMode::OwnOnly, property_filter: v8::PropertyFilter::ONLY_ENUMERABLE | v8::PropertyFilter::SKIP_SYMBOLS, index_filter: v8::IndexFilter::IncludeIndices, key_conversion: v8::KeyConversionMode::ConvertToString };
    if let Some(names) = source.get_own_property_names(scope, filter) {
      for index in 0..names.length() {
        let Some(key) = names.get_index(scope, index) else { continue };
        let Some(value) = source.get(scope, key) else { return Err(Throw::Pending) };
        copy.set(scope, key, value);
      }
    }
  }
  rv.set(copy.into());
  Ok(())
});

h!(empty_list(scope, args, rv) {
  this_connection(scope, args, |_| ())?;
  rv.set(v8::Array::new(scope, 0).into());
  Ok(())
});

h!(get_stats(scope, args, rv) {
  this_connection(scope, args, |_| ())?;
  let map = v8::Map::new(scope).into();
  resolve_with(scope, rv, map)
});

h!(connection_close(scope, args, rv) {
  let timers = this_connection(scope, args, |connection| {
    connection.closed = true;
    connection.signaling = "closed";
    std::mem::take(&mut connection.timers)
  })?;
  for timer in timers {
    crate::impls::device::cancel(timer);
  }
  Ok(())
});

h!(local_description(scope, args, rv) {
  let id = host::this_obj(scope, args)?;
  let (local, existing) = this_connection(scope, args, |connection| (connection.local.clone(), connection.local_object))?;
  let Some((kind, sdp)) = local else {
    rv.set_null();
    return Ok(());
  };
  if let Some(existing) = existing {
    rv.set(obj_value(scope, existing));
    return Ok(());
  }
  let realm = connection_realm(id);
  let object = host::wrap_new(scope, Backing::Data(Box::new(DescriptionData { kind, sdp })), realm, "RTCSessionDescription");
  let object_id = host::obj_id(scope, object);
  host::data_mut::<ConnectionData, _>(id, |connection| connection.local_object = object_id);
  rv.set(object.into());
  Ok(())
});

h!(connection_null(scope, args, rv) {
  this_connection(scope, args, |_| ())?;
  rv.set_null();
  Ok(())
});

h!(connection_state(scope, args, rv) {
  let name = member_name(args);
  let value = this_connection(scope, args, |connection| match name.as_str() {
    "signalingState" => connection.signaling,
    "iceGatheringState" => connection.gathering,
    _ => {
      if connection.closed { "closed" } else { "new" }
    }
  })?;
  set_str(scope, rv, value)
});

pub fn entries() -> Vec<Entry> {
    use Kind::*;
    vec![
        (
            "RTCSessionDescription",
            "constructor",
            Construct,
            description_constructor,
        ),
        ("RTCSessionDescription", "type", Get, description_field),
        ("RTCSessionDescription", "sdp", Get, description_field),
        ("RTCSessionDescription", "type", Set, description_set_field),
        ("RTCSessionDescription", "sdp", Set, description_set_field),
        (
            "RTCSessionDescription",
            "toJSON",
            Method,
            description_to_json,
        ),
        (
            "RTCIceCandidate",
            "constructor",
            Construct,
            candidate_constructor,
        ),
        ("RTCIceCandidate", "candidate", Get, candidate_field),
        ("RTCIceCandidate", "sdpMid", Get, candidate_field),
        ("RTCIceCandidate", "sdpMLineIndex", Get, candidate_field),
        ("RTCIceCandidate", "foundation", Get, candidate_field),
        ("RTCIceCandidate", "component", Get, candidate_field),
        ("RTCIceCandidate", "priority", Get, candidate_field),
        ("RTCIceCandidate", "address", Get, candidate_field),
        ("RTCIceCandidate", "protocol", Get, candidate_field),
        ("RTCIceCandidate", "port", Get, candidate_field),
        ("RTCIceCandidate", "type", Get, candidate_field),
        ("RTCIceCandidate", "tcpType", Get, candidate_field),
        ("RTCIceCandidate", "relatedAddress", Get, candidate_field),
        ("RTCIceCandidate", "relatedPort", Get, candidate_field),
        ("RTCIceCandidate", "usernameFragment", Get, candidate_field),
        ("RTCIceCandidate", "relayProtocol", Get, candidate_field),
        ("RTCIceCandidate", "url", Get, candidate_field),
        ("RTCIceCandidate", "toJSON", Method, candidate_to_json),
        (
            "RTCPeerConnectionIceEvent",
            "constructor",
            Construct,
            ice_event_constructor,
        ),
        (
            "RTCPeerConnectionIceEvent",
            "candidate",
            Get,
            ice_event_candidate,
        ),
        ("RTCDataChannel", "label", Get, channel_field),
        ("RTCDataChannel", "ordered", Get, channel_field),
        ("RTCDataChannel", "maxPacketLifeTime", Get, channel_field),
        ("RTCDataChannel", "maxRetransmits", Get, channel_field),
        ("RTCDataChannel", "protocol", Get, channel_field),
        ("RTCDataChannel", "negotiated", Get, channel_field),
        ("RTCDataChannel", "id", Get, channel_field),
        ("RTCDataChannel", "readyState", Get, channel_field),
        ("RTCDataChannel", "bufferedAmount", Get, channel_field),
        (
            "RTCDataChannel",
            "bufferedAmountLowThreshold",
            Get,
            channel_field,
        ),
        (
            "RTCDataChannel",
            "bufferedAmountLowThreshold",
            Set,
            channel_set_threshold,
        ),
        ("RTCDataChannel", "binaryType", Get, channel_field),
        ("RTCDataChannel", "binaryType", Set, channel_set_binary_type),
        ("RTCDataChannel", "close", Method, channel_close),
        ("RTCDataChannel", "send", Method, channel_send),
        (
            "RTCRtpSender",
            "getCapabilities",
            StaticMethod,
            get_capabilities,
        ),
        (
            "RTCRtpReceiver",
            "getCapabilities",
            StaticMethod,
            get_capabilities,
        ),
        (
            "RTCPeerConnection",
            "constructor",
            Construct,
            connection_constructor,
        ),
        (
            "RTCPeerConnection",
            "createDataChannel",
            Method,
            create_data_channel,
        ),
        ("RTCPeerConnection", "createOffer", Method, create_offer),
        ("RTCPeerConnection", "createAnswer", Method, create_answer),
        (
            "RTCPeerConnection",
            "setLocalDescription",
            Method,
            set_local_description,
        ),
        (
            "RTCPeerConnection",
            "setRemoteDescription",
            Method,
            set_remote_description,
        ),
        (
            "RTCPeerConnection",
            "addIceCandidate",
            Method,
            add_ice_candidate,
        ),
        (
            "RTCPeerConnection",
            "getConfiguration",
            Method,
            get_configuration,
        ),
        ("RTCPeerConnection", "getSenders", Method, empty_list),
        ("RTCPeerConnection", "getReceivers", Method, empty_list),
        ("RTCPeerConnection", "getTransceivers", Method, empty_list),
        ("RTCPeerConnection", "getStats", Method, get_stats),
        ("RTCPeerConnection", "close", Method, connection_close),
        (
            "RTCPeerConnection",
            "localDescription",
            Get,
            local_description,
        ),
        (
            "RTCPeerConnection",
            "pendingLocalDescription",
            Get,
            local_description,
        ),
        (
            "RTCPeerConnection",
            "currentLocalDescription",
            Get,
            connection_null,
        ),
        (
            "RTCPeerConnection",
            "remoteDescription",
            Get,
            connection_null,
        ),
        (
            "RTCPeerConnection",
            "currentRemoteDescription",
            Get,
            connection_null,
        ),
        (
            "RTCPeerConnection",
            "pendingRemoteDescription",
            Get,
            connection_null,
        ),
        (
            "RTCPeerConnection",
            "canTrickleIceCandidates",
            Get,
            connection_null,
        ),
        ("RTCPeerConnection", "sctp", Get, connection_null),
        ("RTCPeerConnection", "signalingState", Get, connection_state),
        (
            "RTCPeerConnection",
            "iceGatheringState",
            Get,
            connection_state,
        ),
        (
            "RTCPeerConnection",
            "iceConnectionState",
            Get,
            connection_state,
        ),
        (
            "RTCPeerConnection",
            "connectionState",
            Get,
            connection_state,
        ),
    ]
}
