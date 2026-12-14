use super::util::*;
use crate::bindings::{Kind, Throw};
use crate::dom::{ObjId, RealmId};
use crate::h;
use crate::host::{self, Backing, EventData, with};
use crate::impls::Entry;
use crate::impls::device::{field, field_bool, field_f64, rejected, resolve_undefined};

fn recorded_context(key: &str) -> Option<f64> {
    crate::machine::value("audioContext")
        .and_then(|context| context.get(key))
        .and_then(|value| value.as_f64())
}
const COMPRESSOR_PRE_DELAY: f64 = 0.006;
const FLOAT_LIMIT: f64 = f32::MAX as f64;

struct Recorded {
    sample_rate: f64,
    length: usize,
    oscillator_type: String,
    frequency: f64,
    compressor: Vec<(String, f64)>,
    samples: Vec<f32>,
}

fn recorded() -> &'static Recorded {
    crate::machine::memo(crate::machine::Slot::Audio, || {
        let data: serde_json::Value =
            serde_json::from_value(crate::machine::file("audio-triangle-compressor.json")).unwrap();
        Recorded {
            sample_rate: data["sampleRate"].as_f64().unwrap_or(0.0),
            length: data["length"].as_u64().unwrap_or(0) as usize,
            oscillator_type: data["oscillator"]["type"]
                .as_str()
                .unwrap_or("")
                .to_string(),
            frequency: data["oscillator"]["frequency"].as_f64().unwrap_or(0.0),
            compressor: data["compressor"]
                .as_object()
                .map(|map| {
                    map.iter()
                        .map(|(name, value)| (name.clone(), value.as_f64().unwrap_or(0.0)))
                        .collect()
                })
                .unwrap_or_default(),
            samples: data["samples"]
                .as_array()
                .map(|items| {
                    items
                        .iter()
                        .map(|item| item.as_f64().unwrap_or(0.0) as f32)
                        .collect()
                })
                .unwrap_or_default(),
        }
    })
}

fn fround(value: f64) -> f64 {
    value as f32 as f64
}

fn js_clamp(value: f64, min: f64, max: f64) -> f64 {
    if value.is_nan() {
        return value;
    }
    value.max(min).min(max)
}

fn js_round(value: f64) -> f64 {
    (value + 0.5).floor()
}

fn illegal() -> Throw {
    Throw::Type("Illegal invocation".into())
}

pub struct ParamData {
    value: f64,
    default_value: f64,
    min: f64,
    max: f64,
    rate: &'static str,
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum NodeKind {
    Destination,
    Oscillator,
    Compressor,
    BufferSource,
    Gain,
    Analyser,
}

pub struct NodeData {
    kind: NodeKind,
    context: ObjId,
    inputs: Vec<ObjId>,
    params: Vec<(&'static str, ObjId)>,
    wave: String,
    buffer: Option<ObjId>,
    started: bool,
    channel_count: u32,
    count_mode: String,
    interpretation: String,
    fft_size: u32,
    min_decibels: f64,
    max_decibels: f64,
    smoothing: f64,
}

pub struct BufferData {
    sample_rate: f64,
    length: usize,
    channels: Vec<v8::Global<v8::Float32Array>>,
}

pub struct ContextData {
    offline: bool,
    sample_rate: f64,
    length: usize,
    channels: u32,
    destination: ObjId,
    state: &'static str,
    rendering: bool,
}

fn float_array<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    length: usize,
) -> v8::Local<'s, v8::Float32Array> {
    let buffer = v8::ArrayBuffer::new(scope, length * 4);
    v8::Float32Array::new(scope, buffer, 0, length).expect("Float32Array")
}

fn read_floats(array: v8::Local<v8::Float32Array>) -> Vec<f32> {
    let mut bytes = vec![0u8; array.byte_length()];
    array.copy_contents(&mut bytes);
    bytes
        .as_chunks::<4>()
        .0
        .iter()
        .map(|chunk| f32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]))
        .collect()
}

fn write_floats(array: v8::Local<v8::Float32Array>, offset: usize, values: &[f32]) {
    let bytes: Vec<u8> = values
        .iter()
        .flat_map(|value| value.to_le_bytes())
        .collect();
    crate::impls::device::write_region(
        (array.data() as *mut u8, array.byte_length()),
        offset * 4,
        &bytes,
    );
}

fn new_buffer<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    realm: RealmId,
    channels: usize,
    length: usize,
    sample_rate: f64,
) -> (ObjId, v8::Local<'s, v8::Object>) {
    let arrays: Vec<v8::Global<v8::Float32Array>> = (0..channels)
        .map(|_| {
            let array = float_array(scope, length);
            v8::Global::new(scope, array)
        })
        .collect();
    let object = host::wrap_new(
        scope,
        Backing::Data(Box::new(BufferData {
            sample_rate,
            length,
            channels: arrays,
        })),
        realm,
        "AudioBuffer",
    );
    let id = host::obj_id(scope, object).unwrap_or(0);
    (id, object)
}

fn param(value: f64, min: f64, max: f64, rate: &'static str) -> ParamData {
    ParamData {
        value,
        default_value: value,
        min,
        max,
        rate,
    }
}

fn create_node<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    context: ObjId,
    kind: NodeKind,
    iface: &str,
    params: Vec<(&'static str, ParamData)>,
) -> v8::Local<'s, v8::Object> {
    let realm = with(|host| host.objects[context as usize].realm);
    let mut param_ids = Vec::new();
    for (name, data) in params {
        let id = host::add_object(Backing::Data(Box::new(data)), realm);
        host::create_wrapper(scope, id, "AudioParam");
        param_ids.push((name, id));
    }
    let count_mode = match kind {
        NodeKind::Destination => "explicit",
        NodeKind::Compressor => "clamped-max",
        _ => "max",
    };
    let node = NodeData {
        kind,
        context,
        inputs: Vec::new(),
        params: param_ids,
        wave: "sine".into(),
        buffer: None,
        started: false,
        channel_count: 2,
        count_mode: count_mode.into(),
        interpretation: "speakers".into(),
        fft_size: 2048,
        min_decibels: -100.0,
        max_decibels: -30.0,
        smoothing: 0.8,
    };
    host::wrap_new(scope, Backing::Data(Box::new(node)), realm, iface)
}

fn this_param<'s, R>(
    scope: &mut v8::PinScope<'s, '_>,
    args: &v8::FunctionCallbackArguments<'s>,
    f: impl FnOnce(&mut ParamData) -> R,
) -> Result<R, Throw> {
    host::this_data::<ParamData, _>(scope, args, f)
}

h!(param_value(scope, args, rv) {
  let value = this_param(scope, args, |data| data.value)?;
  rv.set_double(value);
  Ok(())
});

h!(param_set_value(scope, args, rv) {
  this_param(scope, args, |_| ())?;
  let next = fround(arg_f64(scope, args, 0)?);
  if !next.is_finite() {
    return Err(Throw::Type("Failed to set the 'value' property on 'AudioParam': The provided float value is non-finite.".into()));
  }
  this_param(scope, args, |data| data.value = js_clamp(next, data.min, data.max))?;
  Ok(())
});

h!(param_limits(scope, args, rv) {
  let name = member_name(args);
  let value = this_param(scope, args, |data| match name.as_str() {
    "defaultValue" => data.default_value,
    "minValue" => data.min,
    _ => data.max,
  })?;
  rv.set_double(value);
  Ok(())
});

h!(param_rate(scope, args, rv) {
  let rate = this_param(scope, args, |data| data.rate)?;
  set_str(scope, rv, rate)
});

h!(param_set_rate(scope, args, rv) {
  this_param(scope, args, |_| ())?;
  let rate = arg_string(scope, args, 0)?;
  let rate = match rate.as_str() {
    "a-rate" => "a-rate",
    "k-rate" => "k-rate",
    _ => return Ok(()),
  };
  this_param(scope, args, |data| data.rate = rate)?;
  Ok(())
});

h!(param_schedule_value(scope, args, rv) {
  this_param(scope, args, |_| ())?;
  let next = fround(arg_f64(scope, args, 0)?);
  this_param(scope, args, |data| data.value = js_clamp(next, data.min, data.max))?;
  rv.set(args.this().into());
  Ok(())
});

h!(param_keep(scope, args, rv) {
  this_param(scope, args, |_| ())?;
  rv.set(args.this().into());
  Ok(())
});

fn this_buffer<'s, R>(
    scope: &mut v8::PinScope<'s, '_>,
    args: &v8::FunctionCallbackArguments<'s>,
    f: impl FnOnce(&mut BufferData) -> R,
) -> Result<R, Throw> {
    host::this_data::<BufferData, _>(scope, args, f)
}

fn length_of(value: f64) -> usize {
    if value.is_finite() && value > 0.0 {
        value.trunc() as usize
    } else {
        0
    }
}

h!(buffer_constructor(scope, args, rv) {
  let options = args.get(0);
  if !options.is_object() {
    return Err(Throw::Type("Failed to construct 'AudioBuffer': 1 argument required, but only 0 present.".into()));
  }
  let length = length_of(field_f64(scope, options, "length").unwrap_or(f64::NAN));
  let channels = match field(scope, options, "numberOfChannels") {
    Some(value) => length_of(value.number_value(scope).unwrap_or(f64::NAN)).min(32),
    None => 1,
  };
  let sample_rate = field_f64(scope, options, "sampleRate").unwrap_or(f64::NAN);
  let arrays: Vec<v8::Global<v8::Float32Array>> = (0..channels).map(|_| {
    let array = float_array(scope, length);
    v8::Global::new(scope, array)
  }).collect();
  host::adopt_this(scope, args.this(), Backing::Data(Box::new(BufferData { sample_rate, length, channels: arrays })));
  Ok(())
});

h!(buffer_sample_rate(scope, args, rv) {
  let value = this_buffer(scope, args, |data| data.sample_rate)?;
  rv.set_double(value);
  Ok(())
});

h!(buffer_length(scope, args, rv) {
  let value = this_buffer(scope, args, |data| data.length)?;
  rv.set_double(value as f64);
  Ok(())
});

h!(buffer_duration(scope, args, rv) {
  let value = this_buffer(scope, args, |data| data.length as f64 / data.sample_rate)?;
  rv.set_double(value);
  Ok(())
});

h!(buffer_channel_count(scope, args, rv) {
  let value = this_buffer(scope, args, |data| data.channels.len())?;
  rv.set_uint32(value as u32);
  Ok(())
});

fn channel_of<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    args: &v8::FunctionCallbackArguments<'s>,
    position: i32,
    operation: &str,
) -> Result<v8::Local<'s, v8::Float32Array>, Throw> {
    let channels = this_buffer(scope, args, |data| data.channels.clone())?;
    let value = args.get(position);
    let index = value.number_value(scope).unwrap_or(f64::NAN);
    let found = if index.is_finite() && index >= 0.0 && index.fract() == 0.0 {
        channels.get(index as usize)
    } else {
        None
    };
    match found {
        Some(channel) => Ok(v8::Local::new(scope, channel)),
        None => {
            let shown = host::to_string(scope, value)?;
            Err(Throw::Dom(
                "IndexSizeError",
                format!(
                    "Failed to execute '{operation}' on 'AudioBuffer': channel index ({shown}) exceeds number of channels ({})",
                    channels.len()
                ),
            ))
        }
    }
}

h!(buffer_get_channel_data(scope, args, rv) {
  this_buffer(scope, args, |_| ())?;
  need(args, 1, "getChannelData", "AudioBuffer")?;
  let channel = channel_of(scope, args, 0, "getChannelData")?;
  rv.set(channel.into());
  Ok(())
});

fn float_argument<'s>(
    args: &v8::FunctionCallbackArguments<'s>,
    operation: &str,
) -> Result<v8::Local<'s, v8::Float32Array>, Throw> {
    v8::Local::<v8::Float32Array>::try_from(args.get(0)).map_err(|_| Throw::Type(format!("Failed to execute '{operation}' on 'AudioBuffer': parameter 1 is not of type 'Float32Array'.")))
}

fn offset_argument<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    args: &v8::FunctionCallbackArguments<'s>,
) -> usize {
    length_of(args.get(2).number_value(scope).unwrap_or(0.0))
}

h!(buffer_copy_from_channel(scope, args, rv) {
  this_buffer(scope, args, |_| ())?;
  need(args, 2, "copyFromChannel", "AudioBuffer")?;
  let destination = float_argument(args, "copyFromChannel")?;
  let channel = channel_of(scope, args, 1, "copyFromChannel")?;
  let start = offset_argument(scope, args);
  let source = read_floats(channel);
  let count = destination.byte_length() / 4;
  let begin = start.min(source.len());
  let end = start.saturating_add(count).min(source.len());
  write_floats(destination, 0, &source[begin..end]);
  Ok(())
});

h!(buffer_copy_to_channel(scope, args, rv) {
  this_buffer(scope, args, |_| ())?;
  need(args, 2, "copyToChannel", "AudioBuffer")?;
  let source = float_argument(args, "copyToChannel")?;
  let channel = channel_of(scope, args, 1, "copyToChannel")?;
  let start = offset_argument(scope, args);
  let length = channel.byte_length() / 4;
  if start >= length {
    return Ok(());
  }
  let values = read_floats(source);
  let count = values.len().min(length - start);
  write_floats(channel, start, &values[..count]);
  Ok(())
});

fn this_node<'s, R>(
    scope: &mut v8::PinScope<'s, '_>,
    args: &v8::FunctionCallbackArguments<'s>,
    f: impl FnOnce(&mut NodeData) -> R,
) -> Result<R, Throw> {
    host::this_data::<NodeData, _>(scope, args, f)
}

fn value_obj<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    value: v8::Local<'s, v8::Value>,
) -> Option<ObjId> {
    let object = value.to_object(scope).filter(|_| value.is_object())?;
    host::obj_id(scope, object)
}

h!(node_connect(scope, args, rv) {
  let id = host::this_obj(scope, args)?;
  let source_context = host::data_ref::<NodeData, _>(id, |node| node.context).ok_or_else(illegal)?;
  let destination = args.get(0);
  let target = value_obj(scope, destination);
  let target_context = target.and_then(|target| host::data_ref::<NodeData, _>(target, |node| node.context));
  match (target, target_context) {
    (Some(target), Some(context)) => {
      if context != source_context {
        return Err(Throw::Dom("InvalidAccessError", "Failed to execute 'connect' on 'AudioNode': cannot connect to an AudioNode belonging to a different audio context.".into()));
      }
      host::data_mut::<NodeData, _>(target, |node| {
        if !node.inputs.contains(&id) {
          node.inputs.push(id);
        }
      });
      rv.set(destination);
      Ok(())
    }
    (Some(target), None) if host::data_ref::<ParamData, _>(target, |_| ()).is_some() => {
      rv.set_undefined();
      Ok(())
    }
    _ => Err(Throw::Type("Failed to execute 'connect' on 'AudioNode': Overload resolution failed.".into())),
  }
});

h!(node_disconnect(scope, args, rv) {
  let id = host::this_obj(scope, args)?;
  host::data_ref::<NodeData, _>(id, |_| ()).ok_or_else(illegal)?;
  if let Some(target) = value_obj(scope, args.get(0)) {
    host::data_mut::<NodeData, _>(target, |node| node.inputs.retain(|input| *input != id));
  }
  Ok(())
});

h!(node_context(scope, args, rv) {
  let context = this_node(scope, args, |node| node.context)?;
  rv.set(crate::impls::device::obj_value(scope, context));
  Ok(())
});

h!(node_inputs(scope, args, rv) {
  let kind = this_node(scope, args, |node| node.kind)?;
  rv.set_uint32(if matches!(kind, NodeKind::Oscillator | NodeKind::BufferSource) { 0 } else { 1 });
  Ok(())
});

h!(node_outputs(scope, args, rv) {
  let kind = this_node(scope, args, |node| node.kind)?;
  rv.set_uint32(if kind == NodeKind::Destination { 0 } else { 1 });
  Ok(())
});

h!(node_channel_count(scope, args, rv) {
  let (kind, context, count) = this_node(scope, args, |node| (node.kind, node.context, node.channel_count))?;
  let count = if kind == NodeKind::Destination { host::data_ref::<ContextData, _>(context, |data| data.channels).unwrap_or(2) } else { count };
  rv.set_uint32(count);
  Ok(())
});

h!(node_set_channel_count(scope, args, rv) {
  this_node(scope, args, |_| ())?;
  let count = arg_u32(scope, args, 0)?;
  if count == 0 || count > 32 {
    return Err(Throw::Dom("NotSupportedError", format!("Failed to set the 'channelCount' property on 'AudioNode': The channel count provided ({count}) is outside the range [1, 32].")));
  }
  this_node(scope, args, |node| node.channel_count = count)?;
  Ok(())
});

h!(node_channel_mode(scope, args, rv) {
  let name = member_name(args);
  let value = this_node(scope, args, |node| if name == "channelCountMode" { node.count_mode.clone() } else { node.interpretation.clone() })?;
  set_str(scope, rv, &value)
});

h!(node_set_channel_mode(scope, args, rv) {
  this_node(scope, args, |_| ())?;
  let name = member_name(args);
  let value = arg_string(scope, args, 0)?;
  let valid = if name == "channelCountMode" { matches!(value.as_str(), "max" | "clamped-max" | "explicit") } else { matches!(value.as_str(), "speakers" | "discrete") };
  if valid {
    this_node(scope, args, |node| if name == "channelCountMode" { node.count_mode = value } else { node.interpretation = value })?;
  }
  Ok(())
});

h!(source_start(scope, args, rv) {
  let started = this_node(scope, args, |node| node.started)?;
  if started {
    return Err(Throw::Dom("InvalidStateError", "Failed to execute 'start' on 'AudioScheduledSourceNode': cannot call start more than once.".into()));
  }
  this_node(scope, args, |node| node.started = true)?;
  Ok(())
});

h!(source_stop(scope, args, rv) {
  let started = this_node(scope, args, |node| node.started)?;
  if !started {
    return Err(Throw::Dom("InvalidStateError", "Failed to execute 'stop' on 'AudioScheduledSourceNode': cannot call stop without calling start first.".into()));
  }
  Ok(())
});

h!(node_param(scope, args, rv) {
  let name = member_name(args);
  let found = this_node(scope, args, |node| node.params.iter().find(|(param, _)| *param == name).map(|(_, id)| *id))?;
  match found {
    Some(id) => rv.set(crate::impls::device::obj_value(scope, id)),
    None => rv.set_undefined(),
  }
  Ok(())
});

h!(oscillator_type(scope, args, rv) {
  let wave = this_node(scope, args, |node| node.wave.clone())?;
  set_str(scope, rv, &wave)
});

h!(oscillator_set_type(scope, args, rv) {
  this_node(scope, args, |_| ())?;
  let wave = arg_string(scope, args, 0)?;
  if matches!(wave.as_str(), "sine" | "square" | "sawtooth" | "triangle") {
    this_node(scope, args, |node| node.wave = wave)?;
  }
  Ok(())
});

h!(compressor_reduction(scope, args, rv) {
  this_node(scope, args, |_| ())?;
  rv.set_double(0.0);
  Ok(())
});

h!(source_buffer(scope, args, rv) {
  let buffer = this_node(scope, args, |node| node.buffer)?;
  match buffer {
    Some(buffer) => rv.set(crate::impls::device::obj_value(scope, buffer)),
    None => rv.set_null(),
  }
  Ok(())
});

h!(source_set_buffer(scope, args, rv) {
  this_node(scope, args, |_| ())?;
  let value = args.get(0);
  let buffer = if value.is_null() {
    None
  } else {
    match value_obj(scope, value).filter(|id| host::data_ref::<BufferData, _>(*id, |_| ()).is_some()) {
      Some(id) => Some(id),
      None => return Err(Throw::Type("Failed to set the 'buffer' property on 'AudioBufferSourceNode': Failed to convert value to 'AudioBuffer'.".into())),
    }
  };
  this_node(scope, args, |node| node.buffer = buffer)?;
  Ok(())
});

h!(analyser_fft_size(scope, args, rv) {
  let size = this_node(scope, args, |node| node.fft_size)?;
  rv.set_uint32(size);
  Ok(())
});

h!(analyser_set_fft_size(scope, args, rv) {
  this_node(scope, args, |_| ())?;
  let size = arg_u32(scope, args, 0)?;
  if !(32..=32768).contains(&size) || !size.is_power_of_two() {
    return Err(Throw::Dom("IndexSizeError", format!("Failed to set the 'fftSize' property on 'AnalyserNode': The value provided ({size}) is not a power of two between 32 and 32768.")));
  }
  this_node(scope, args, |node| node.fft_size = size)?;
  Ok(())
});

h!(analyser_bin_count(scope, args, rv) {
  let size = this_node(scope, args, |node| node.fft_size)?;
  rv.set_uint32(size / 2);
  Ok(())
});

h!(analyser_number(scope, args, rv) {
  let name = member_name(args);
  let value = this_node(scope, args, |node| match name.as_str() {
    "minDecibels" => node.min_decibels,
    "maxDecibels" => node.max_decibels,
    _ => node.smoothing,
  })?;
  rv.set_double(value);
  Ok(())
});

h!(analyser_set_number(scope, args, rv) {
  this_node(scope, args, |_| ())?;
  let name = member_name(args);
  let value = arg_f64(scope, args, 0)?;
  if !value.is_finite() {
    return Err(Throw::Type(format!("Failed to set the '{name}' property on 'AnalyserNode': The provided double value is non-finite.")));
  }
  this_node(scope, args, |node| match name.as_str() {
    "minDecibels" => node.min_decibels = value,
    "maxDecibels" => node.max_decibels = value,
    _ => node.smoothing = value,
  })?;
  Ok(())
});

h!(analyser_fill(scope, args, rv) {
  let size = this_node(scope, args, |node| node.fft_size)?;
  let name = member_name(args);
  need(args, 1, &name, "AnalyserNode")?;
  let frequency = name.contains("Frequency");
  let count = if frequency { size / 2 } else { size } as usize;
  let target = args.get(0);
  if name.starts_with("getFloat") {
    let array = v8::Local::<v8::Float32Array>::try_from(target).map_err(|_| Throw::Type(format!("Failed to execute '{name}' on 'AnalyserNode': parameter 1 is not of type 'Float32Array'.")))?;
    let length = (array.byte_length() / 4).min(count);
    let fill = if frequency { f32::NEG_INFINITY } else { 0.0 };
    write_floats(array, 0, &vec![fill; length]);
  } else {
    let array = v8::Local::<v8::Uint8Array>::try_from(target).map_err(|_| Throw::Type(format!("Failed to execute '{name}' on 'AnalyserNode': parameter 1 is not of type 'Uint8Array'.")))?;
    let length = array.byte_length().min(count);
    let fill = if frequency { 0u8 } else { 128u8 };
    crate::impls::device::write_region((array.data() as *mut u8, array.byte_length()), 0, &vec![fill; length]);
  }
  Ok(())
});

fn this_context<'s, R>(
    scope: &mut v8::PinScope<'s, '_>,
    args: &v8::FunctionCallbackArguments<'s>,
    f: impl FnOnce(&mut ContextData) -> R,
) -> Result<R, Throw> {
    host::this_data::<ContextData, _>(scope, args, f)
}

fn set_up_context<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    this: v8::Local<'s, v8::Object>,
    offline: bool,
    channels: u32,
    length: usize,
    sample_rate: f64,
) {
    let id = host::adopt_this(
        scope,
        this,
        Backing::Data(Box::new(ContextData {
            offline,
            sample_rate,
            length,
            channels,
            destination: 0,
            state: "suspended",
            rendering: false,
        })),
    );
    let destination = create_node(
        scope,
        id,
        NodeKind::Destination,
        "AudioDestinationNode",
        Vec::new(),
    );
    let destination = host::obj_id(scope, destination).unwrap_or(0);
    host::data_mut::<ContextData, _>(id, |data| data.destination = destination);
}

h!(context_destination(scope, args, rv) {
  let destination = this_context(scope, args, |data| data.destination)?;
  rv.set(crate::impls::device::obj_value(scope, destination));
  Ok(())
});

h!(context_sample_rate(scope, args, rv) {
  let value = this_context(scope, args, |data| data.sample_rate)?;
  rv.set_double(value);
  Ok(())
});

h!(context_current_time(scope, args, rv) {
  let value = this_context(scope, args, |data| if data.offline && data.state == "closed" { data.length as f64 / data.sample_rate } else { 0.0 })?;
  rv.set_double(value);
  Ok(())
});

h!(context_state(scope, args, rv) {
  let state = this_context(scope, args, |data| data.state)?;
  set_str(scope, rv, state)
});

fn context_node<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    args: &v8::FunctionCallbackArguments<'s>,
    rv: &mut v8::ReturnValue<'s, v8::Value>,
    kind: NodeKind,
) -> crate::bindings::Res {
    let sample_rate = this_context(scope, args, |data| data.sample_rate)?;
    let context = host::this_obj(scope, args)?;
    let limit = FLOAT_LIMIT;
    let (iface, params): (&str, Vec<(&'static str, ParamData)>) = match kind {
        NodeKind::Oscillator => {
            let nyquist = sample_rate / 2.0;
            (
                "OscillatorNode",
                vec![
                    ("frequency", param(440.0, -nyquist, nyquist, "a-rate")),
                    ("detune", param(0.0, -153600.0, 153600.0, "a-rate")),
                ],
            )
        }
        NodeKind::Compressor => (
            "DynamicsCompressorNode",
            vec![
                ("threshold", param(-24.0, -100.0, 0.0, "k-rate")),
                ("knee", param(30.0, 0.0, 40.0, "k-rate")),
                ("ratio", param(12.0, 1.0, 20.0, "k-rate")),
                ("attack", param(fround(0.003), 0.0, 1.0, "k-rate")),
                ("release", param(0.25, 0.0, 1.0, "k-rate")),
            ],
        ),
        NodeKind::BufferSource => (
            "AudioBufferSourceNode",
            vec![
                ("playbackRate", param(1.0, -limit, limit, "k-rate")),
                ("detune", param(0.0, -limit, limit, "k-rate")),
            ],
        ),
        NodeKind::Gain => (
            "GainNode",
            vec![("gain", param(1.0, -limit, limit, "a-rate"))],
        ),
        _ => ("AnalyserNode", Vec::new()),
    };
    let node = create_node(scope, context, kind, iface, params);
    rv.set(node.into());
    Ok(())
}

h!(create_oscillator(scope, args, rv) {
  context_node(scope, args, rv, NodeKind::Oscillator)
});

h!(create_compressor(scope, args, rv) {
  context_node(scope, args, rv, NodeKind::Compressor)
});

h!(create_buffer_source(scope, args, rv) {
  context_node(scope, args, rv, NodeKind::BufferSource)
});

h!(create_gain(scope, args, rv) {
  context_node(scope, args, rv, NodeKind::Gain)
});

h!(create_analyser(scope, args, rv) {
  context_node(scope, args, rv, NodeKind::Analyser)
});

fn context_parameters_valid(channels: f64, length: f64, sample_rate: f64) -> bool {
    (1.0..=32.0).contains(&channels) && length >= 1.0 && (3000.0..=768000.0).contains(&sample_rate)
}

h!(create_buffer(scope, args, rv) {
  this_context(scope, args, |_| ())?;
  need(args, 3, "createBuffer", "BaseAudioContext")?;
  let channels = arg_f64(scope, args, 0)?;
  let length = arg_f64(scope, args, 1)?;
  let sample_rate = arg_f64(scope, args, 2)?;
  if !context_parameters_valid(channels, length, sample_rate) {
    return Err(Throw::Dom("NotSupportedError", "Failed to execute 'createBuffer' on 'BaseAudioContext': The buffer parameters are outside the supported range.".into()));
  }
  let realm = crate::impls::window::realm_for_receiver(scope, args);
  let (_, buffer) = new_buffer(scope, realm, channels.trunc() as usize, length_of(length), sample_rate);
  rv.set(buffer.into());
  Ok(())
});

h!(audio_context_constructor(scope, args, rv) {
  let sample_rate = field_f64(scope, args.get(0), "sampleRate").unwrap_or_else(|| recorded_context("sampleRate").unwrap_or(44100.0));
  set_up_context(scope, args.this(), false, 2, 0, sample_rate);
  Ok(())
});

h!(audio_context_base_latency(scope, args, rv) {
  let sample_rate = this_context(scope, args, |data| data.sample_rate)?;
  rv.set_double(recorded_context("baseLatency").unwrap_or(441.0 / sample_rate));
  Ok(())
});

h!(audio_context_output_latency(scope, args, rv) {
  this_context(scope, args, |_| ())?;
  rv.set_double(recorded_context("outputLatency").unwrap_or(0.0));
  Ok(())
});

h!(audio_context_control(scope, args, rv) {
  let name = member_name(args);
  this_context(scope, args, |data| {
    if name == "close" {
      data.state = "closed";
    }
  })?;
  resolve_undefined(scope, rv)
});

h!(offline_context_constructor(scope, args, rv) {
  if args.length() == 0 {
    return Err(Throw::Type("Failed to construct 'OfflineAudioContext': 1 argument required, but only 0 present.".into()));
  }
  let first = args.get(0);
  let (channels, length, sample_rate) = if first.is_object() {
    let channels = match field(scope, first, "numberOfChannels") {
      Some(value) => value.number_value(scope).unwrap_or(f64::NAN),
      None => 1.0,
    };
    (channels, field_f64(scope, first, "length").unwrap_or(f64::NAN), field_f64(scope, first, "sampleRate").unwrap_or(f64::NAN))
  } else {
    (arg_f64(scope, args, 0)?, arg_f64(scope, args, 1)?, arg_f64(scope, args, 2)?)
  };
  if !context_parameters_valid(channels, length, sample_rate) {
    return Err(Throw::Dom("NotSupportedError", "Failed to construct 'OfflineAudioContext': The context parameters are outside the supported range.".into()));
  }
  set_up_context(scope, args.this(), true, channels.trunc() as u32, length_of(length), sample_rate);
  Ok(())
});

h!(offline_context_length(scope, args, rv) {
  let length = this_context(scope, args, |data| data.length)?;
  rv.set_double(length as f64);
  Ok(())
});

h!(offline_context_control(scope, args, rv) {
  this_context(scope, args, |_| ())?;
  resolve_undefined(scope, rv)
});

struct RenderInfo {
    sample_rate: f64,
    length: usize,
}

fn param_value_of(params: &[(&'static str, ObjId)], name: &str) -> Option<f64> {
    let id = params
        .iter()
        .find(|(param, _)| *param == name)
        .map(|(_, id)| *id)?;
    host::data_ref::<ParamData, _>(id, |data| data.value)
}

fn matches_recorded_graph(
    info: &RenderInfo,
    inputs: &[ObjId],
    params: &[(&'static str, ObjId)],
) -> bool {
    let reference = recorded();
    if info.sample_rate != reference.sample_rate
        || info.length != reference.length
        || inputs.len() != 1
    {
        return false;
    }
    let Some((kind, started, wave, source_params)) =
        host::data_ref::<NodeData, _>(inputs[0], |node| {
            (
                node.kind,
                node.started,
                node.wave.clone(),
                node.params.clone(),
            )
        })
    else {
        return false;
    };
    if kind != NodeKind::Oscillator || !started || wave != reference.oscillator_type {
        return false;
    }
    if param_value_of(&source_params, "frequency") != Some(fround(reference.frequency))
        || param_value_of(&source_params, "detune") != Some(0.0)
    {
        return false;
    }
    reference
        .compressor
        .iter()
        .all(|(name, value)| param_value_of(params, name) == Some(fround(*value)))
}

fn mix_inputs<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    info: &RenderInfo,
    inputs: &[ObjId],
    output: &mut [f32],
    visiting: &mut Vec<ObjId>,
) {
    for input in inputs {
        let samples = render(scope, info, *input, visiting);
        for (target, sample) in output.iter_mut().zip(samples) {
            *target = (*target as f64 + sample as f64) as f32;
        }
    }
}

fn render<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    info: &RenderInfo,
    node: ObjId,
    visiting: &mut Vec<ObjId>,
) -> Vec<f32> {
    let mut output = vec![0f32; info.length];
    if visiting.contains(&node) {
        return output;
    }
    let Some((kind, inputs, started, wave, buffer, params)) =
        host::data_ref::<NodeData, _>(node, |data| {
            (
                data.kind,
                data.inputs.clone(),
                data.started,
                data.wave.clone(),
                data.buffer,
                data.params.clone(),
            )
        })
    else {
        return output;
    };
    visiting.push(node);
    match kind {
        NodeKind::BufferSource => {
            let channel = if started {
                buffer.and_then(|buffer| {
                    host::data_ref::<BufferData, _>(buffer, |data| data.channels.first().cloned())
                        .flatten()
                })
            } else {
                None
            };
            if let Some(channel) = channel {
                let data = read_floats(v8::Local::new(scope, &channel));
                let count = data.len().min(output.len());
                output[..count].copy_from_slice(&data[..count]);
            }
        }
        NodeKind::Oscillator => {
            if started {
                let frequency = param_value_of(&params, "frequency").unwrap_or(440.0);
                for (index, target) in output.iter_mut().enumerate() {
                    let phase = ((index as f64 * frequency) / info.sample_rate) % 1.0;
                    let value = match wave.as_str() {
                        "square" => {
                            if phase < 0.5 {
                                1.0
                            } else {
                                -1.0
                            }
                        }
                        "sawtooth" => 2.0 * phase - 1.0,
                        "triangle" => 1.0 - 4.0 * (((phase + 0.25) % 1.0) - 0.5).abs(),
                        _ => (2.0 * std::f64::consts::PI * phase).sin(),
                    };
                    *target = value as f32;
                }
            }
        }
        NodeKind::Compressor => {
            if matches_recorded_graph(info, &inputs, &params) {
                let samples = &recorded().samples;
                let count = samples.len().min(output.len());
                output[..count].copy_from_slice(&samples[..count]);
            } else {
                mix_inputs(scope, info, &inputs, &mut output, visiting);
                let input = output.clone();
                let delay =
                    (js_round(COMPRESSOR_PRE_DELAY * info.sample_rate) as usize).min(output.len());
                output.iter_mut().for_each(|sample| *sample = 0.0);
                let count = output.len() - delay;
                output[delay..].copy_from_slice(&input[..count]);
            }
        }
        NodeKind::Gain => {
            let gain = param_value_of(&params, "gain").unwrap_or(1.0);
            mix_inputs(scope, info, &inputs, &mut output, visiting);
            for sample in output.iter_mut() {
                *sample = (*sample as f64 * gain) as f32;
            }
        }
        NodeKind::Destination | NodeKind::Analyser => {
            mix_inputs(scope, info, &inputs, &mut output, visiting)
        }
    }
    visiting.pop();
    output
}

h!(start_rendering(scope, args, rv) {
  let id = host::this_obj(scope, args)?;
  let started = host::data_mut::<ContextData, _>(id, |data| {
    if data.rendering {
      return false;
    }
    data.rendering = true;
    data.state = "running";
    true
  });
  match started {
    None => return Err(illegal()),
    Some(false) => {
      let error = crate::impls::dom_exception(scope, "InvalidStateError", "Failed to execute 'startRendering' on 'OfflineAudioContext': cannot call startRendering more than once");
      rv.set(rejected(scope, error));
      return Ok(());
    }
    Some(true) => {}
  }
  let resolver = v8::PromiseResolver::new(scope).unwrap();
  let promise = resolver.get_promise(scope);
  let resolver = v8::Global::new(scope, resolver);
  let realm = with(|host| host.objects[id as usize].realm);
  crate::impls::device::schedule(scope, realm, 1.0, Box::new(move |scope| finish_rendering(scope, id, resolver)));
  rv.set(promise.into());
  Ok(())
});

fn finish_rendering<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    context: ObjId,
    resolver: v8::Global<v8::PromiseResolver>,
) {
    let Some((destination, channels, length, sample_rate)) =
        host::data_ref::<ContextData, _>(context, |data| {
            (
                data.destination,
                data.channels,
                data.length,
                data.sample_rate,
            )
        })
    else {
        return;
    };
    let info = RenderInfo {
        sample_rate,
        length,
    };
    let samples = render(scope, &info, destination, &mut Vec::new());
    let realm = with(|host| host.objects[context as usize].realm);
    let (buffer_id, buffer) = new_buffer(scope, realm, channels as usize, length, sample_rate);
    let arrays = host::data_ref::<BufferData, _>(buffer_id, |data| data.channels.clone())
        .unwrap_or_default();
    for array in arrays {
        let array = v8::Local::new(scope, &array);
        write_floats(array, 0, &samples);
    }
    host::data_mut::<ContextData, _>(context, |data| data.state = "closed");
    let stamp = host::realm_now(realm);
    let mut event = EventData::new("complete", false, false, true, stamp);
    let buffer_value: v8::Local<v8::Value> = buffer.into();
    event.extra.insert(
        "renderedBuffer".into(),
        v8::Global::new(scope, buffer_value),
    );
    let (event, _) =
        crate::impls::events::create_event(scope, realm, "OfflineAudioCompletionEvent", event);
    let resolver = v8::Local::new(scope, &resolver);
    resolver.resolve(scope, buffer_value);
    crate::impls::events::fire(scope, context, "statechange", false, false);
    crate::impls::events::dispatch(scope, context, event);
}

h!(completion_event_constructor(scope, args, rv) {
  if args.length() < 2 {
    return Err(Throw::Type(format!("Failed to construct 'OfflineAudioCompletionEvent': 2 arguments required, but only {} present.", args.length())));
  }
  let kind = arg_string(scope, args, 0)?;
  let init = args.get(1);
  let buffer = field(scope, init, "renderedBuffer").filter(|value| value_obj(scope, *value).and_then(|id| host::data_ref::<BufferData, _>(id, |_| ())).is_some());
  let Some(buffer) = buffer else {
    return Err(Throw::Type("Failed to construct 'OfflineAudioCompletionEvent': Failed to read the 'renderedBuffer' property from 'OfflineAudioCompletionEventInit': Required member is undefined.".into()));
  };
  let realm = host::realm_of_context(scope);
  let mut data = EventData::new(&kind, field_bool(scope, init, "bubbles").unwrap_or(false), field_bool(scope, init, "cancelable").unwrap_or(false), false, host::realm_now(realm));
  data.extra.insert("renderedBuffer".into(), v8::Global::new(scope, buffer));
  host::adopt_this(scope, args.this(), Backing::Event(Box::new(data)));
  Ok(())
});

h!(completion_rendered_buffer(scope, args, rv) {
  let id = host::this_obj(scope, args)?;
  let buffer = crate::impls::events::event_data(id, |data| data.extra.get("renderedBuffer").cloned()).flatten().ok_or_else(illegal)?;
  rv.set(v8::Local::new(scope, &buffer));
  Ok(())
});

pub fn entries() -> Vec<Entry> {
    use Kind::*;
    vec![
        ("AudioParam", "value", Get, param_value),
        ("AudioParam", "value", Set, param_set_value),
        ("AudioParam", "defaultValue", Get, param_limits),
        ("AudioParam", "minValue", Get, param_limits),
        ("AudioParam", "maxValue", Get, param_limits),
        ("AudioParam", "automationRate", Get, param_rate),
        ("AudioParam", "automationRate", Set, param_set_rate),
        ("AudioParam", "setValueAtTime", Method, param_schedule_value),
        (
            "AudioParam",
            "linearRampToValueAtTime",
            Method,
            param_schedule_value,
        ),
        (
            "AudioParam",
            "exponentialRampToValueAtTime",
            Method,
            param_schedule_value,
        ),
        (
            "AudioParam",
            "setTargetAtTime",
            Method,
            param_schedule_value,
        ),
        ("AudioParam", "cancelScheduledValues", Method, param_keep),
        ("AudioParam", "cancelAndHoldAtTime", Method, param_keep),
        ("AudioParam", "setValueCurveAtTime", Method, param_keep),
        ("AudioBuffer", "constructor", Construct, buffer_constructor),
        ("AudioBuffer", "sampleRate", Get, buffer_sample_rate),
        ("AudioBuffer", "length", Get, buffer_length),
        ("AudioBuffer", "duration", Get, buffer_duration),
        ("AudioBuffer", "numberOfChannels", Get, buffer_channel_count),
        (
            "AudioBuffer",
            "getChannelData",
            Method,
            buffer_get_channel_data,
        ),
        (
            "AudioBuffer",
            "copyFromChannel",
            Method,
            buffer_copy_from_channel,
        ),
        (
            "AudioBuffer",
            "copyToChannel",
            Method,
            buffer_copy_to_channel,
        ),
        ("AudioNode", "connect", Method, node_connect),
        ("AudioNode", "disconnect", Method, node_disconnect),
        ("AudioNode", "context", Get, node_context),
        ("AudioNode", "numberOfInputs", Get, node_inputs),
        ("AudioNode", "numberOfOutputs", Get, node_outputs),
        ("AudioNode", "channelCount", Get, node_channel_count),
        ("AudioNode", "channelCount", Set, node_set_channel_count),
        ("AudioNode", "channelCountMode", Get, node_channel_mode),
        ("AudioNode", "channelCountMode", Set, node_set_channel_mode),
        ("AudioNode", "channelInterpretation", Get, node_channel_mode),
        (
            "AudioNode",
            "channelInterpretation",
            Set,
            node_set_channel_mode,
        ),
        ("AudioScheduledSourceNode", "start", Method, source_start),
        ("AudioScheduledSourceNode", "stop", Method, source_stop),
        ("AudioBufferSourceNode", "start", Method, source_start),
        (
            "AudioDestinationNode",
            "maxChannelCount",
            Get,
            node_channel_count,
        ),
        ("OscillatorNode", "type", Get, oscillator_type),
        ("OscillatorNode", "type", Set, oscillator_set_type),
        ("OscillatorNode", "frequency", Get, node_param),
        ("OscillatorNode", "detune", Get, node_param),
        ("DynamicsCompressorNode", "threshold", Get, node_param),
        ("DynamicsCompressorNode", "knee", Get, node_param),
        ("DynamicsCompressorNode", "ratio", Get, node_param),
        ("DynamicsCompressorNode", "attack", Get, node_param),
        ("DynamicsCompressorNode", "release", Get, node_param),
        (
            "DynamicsCompressorNode",
            "reduction",
            Get,
            compressor_reduction,
        ),
        ("AudioBufferSourceNode", "buffer", Get, source_buffer),
        ("AudioBufferSourceNode", "buffer", Set, source_set_buffer),
        ("AudioBufferSourceNode", "playbackRate", Get, node_param),
        ("AudioBufferSourceNode", "detune", Get, node_param),
        ("GainNode", "gain", Get, node_param),
        ("AnalyserNode", "fftSize", Get, analyser_fft_size),
        ("AnalyserNode", "fftSize", Set, analyser_set_fft_size),
        ("AnalyserNode", "frequencyBinCount", Get, analyser_bin_count),
        ("AnalyserNode", "minDecibels", Get, analyser_number),
        ("AnalyserNode", "minDecibels", Set, analyser_set_number),
        ("AnalyserNode", "maxDecibels", Get, analyser_number),
        ("AnalyserNode", "maxDecibels", Set, analyser_set_number),
        (
            "AnalyserNode",
            "smoothingTimeConstant",
            Get,
            analyser_number,
        ),
        (
            "AnalyserNode",
            "smoothingTimeConstant",
            Set,
            analyser_set_number,
        ),
        (
            "AnalyserNode",
            "getFloatFrequencyData",
            Method,
            analyser_fill,
        ),
        (
            "AnalyserNode",
            "getByteFrequencyData",
            Method,
            analyser_fill,
        ),
        (
            "AnalyserNode",
            "getFloatTimeDomainData",
            Method,
            analyser_fill,
        ),
        (
            "AnalyserNode",
            "getByteTimeDomainData",
            Method,
            analyser_fill,
        ),
        ("BaseAudioContext", "destination", Get, context_destination),
        ("BaseAudioContext", "sampleRate", Get, context_sample_rate),
        ("BaseAudioContext", "currentTime", Get, context_current_time),
        ("BaseAudioContext", "state", Get, context_state),
        (
            "BaseAudioContext",
            "createOscillator",
            Method,
            create_oscillator,
        ),
        (
            "BaseAudioContext",
            "createDynamicsCompressor",
            Method,
            create_compressor,
        ),
        (
            "BaseAudioContext",
            "createBufferSource",
            Method,
            create_buffer_source,
        ),
        ("BaseAudioContext", "createGain", Method, create_gain),
        (
            "BaseAudioContext",
            "createAnalyser",
            Method,
            create_analyser,
        ),
        ("BaseAudioContext", "createBuffer", Method, create_buffer),
        (
            "AudioContext",
            "constructor",
            Construct,
            audio_context_constructor,
        ),
        (
            "AudioContext",
            "baseLatency",
            Get,
            audio_context_base_latency,
        ),
        (
            "AudioContext",
            "outputLatency",
            Get,
            audio_context_output_latency,
        ),
        ("AudioContext", "resume", Method, audio_context_control),
        ("AudioContext", "suspend", Method, audio_context_control),
        ("AudioContext", "close", Method, audio_context_control),
        (
            "OfflineAudioContext",
            "constructor",
            Construct,
            offline_context_constructor,
        ),
        ("OfflineAudioContext", "length", Get, offline_context_length),
        (
            "OfflineAudioContext",
            "startRendering",
            Method,
            start_rendering,
        ),
        (
            "OfflineAudioContext",
            "resume",
            Method,
            offline_context_control,
        ),
        (
            "OfflineAudioContext",
            "suspend",
            Method,
            offline_context_control,
        ),
        (
            "OfflineAudioCompletionEvent",
            "constructor",
            Construct,
            completion_event_constructor,
        ),
        (
            "OfflineAudioCompletionEvent",
            "renderedBuffer",
            Get,
            completion_rendered_buffer,
        ),
    ]
}
