use super::canvas::{
    as_object, current_size, js_number, number_of, object_id, owner_value, recorded_shader_pixels,
    rejected, resolved, string_of, to_uint32,
};
use super::util::*;
use crate::bindings::{Kind, Throw, v8_str};
use crate::dom::ObjId;
use crate::h;
use crate::host::{self, Backing, with};
use crate::impls::Entry;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::marker::PhantomData;

struct OrderedMap<V>(Vec<(String, V)>);

impl<V> Default for OrderedMap<V> {
    fn default() -> Self {
        OrderedMap(Vec::new())
    }
}

impl<V> OrderedMap<V> {
    fn get(&self, key: &str) -> Option<&V> {
        self.0
            .iter()
            .find(|(name, _)| name == key)
            .map(|(_, value)| value)
    }
}

struct OrderedMapVisitor<V>(PhantomData<V>);

impl<'de, V: Deserialize<'de>> serde::de::Visitor<'de> for OrderedMapVisitor<V> {
    type Value = OrderedMap<V>;

    fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
        formatter.write_str("a map")
    }

    fn visit_map<A: serde::de::MapAccess<'de>>(
        self,
        mut access: A,
    ) -> Result<Self::Value, A::Error> {
        let mut entries = Vec::new();
        while let Some(entry) = access.next_entry::<String, V>()? {
            entries.push(entry);
        }
        Ok(OrderedMap(entries))
    }
}

impl<'de, V: Deserialize<'de>> Deserialize<'de> for OrderedMap<V> {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_map(OrderedMapVisitor(PhantomData))
    }
}

#[derive(Deserialize, Default)]
struct ExtensionShape {
    #[serde(default)]
    constants: OrderedMap<f64>,
    #[serde(default)]
    methods: Vec<String>,
}

#[derive(Deserialize, Default)]
struct InterfaceFile {
    #[serde(default)]
    extensions: OrderedMap<ExtensionShape>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct ContextData {
    version: String,
    shading_language_version: String,
    extensions: Vec<String>,
    parameters: HashMap<String, serde_json::Value>,
    #[serde(default)]
    extension_parameters: OrderedMap<HashMap<String, serde_json::Value>>,
    #[serde(default)]
    precision: HashMap<String, HashMap<String, Vec<f64>>>,
    #[serde(default)]
    renderbuffer_samples: Option<HashMap<String, Option<Vec<f64>>>>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct RecordedFile {
    default_power_preference: String,
    webgl: ContextData,
    webgl2: ContextData,
    #[serde(default)]
    extra_extension_constants: OrderedMap<OrderedMap<f64>>,
}

fn recorded() -> &'static RecordedFile {
    crate::machine::memo(crate::machine::Slot::Webgl, || {
        serde_json::from_value(crate::machine::file("webgl-chrome-158-llvmpipe.json"))
            .expect("webgl-chrome-158-llvmpipe.json parses")
    })
}

fn interface_file() -> &'static InterfaceFile {
    crate::machine::memo(crate::machine::Slot::WebglInterface, || {
        serde_json::from_value(crate::machine::file("webgl-interface.json"))
            .expect("webgl-interface.json parses")
    })
}

const VERSION: f64 = 7938.0;
const UNMASKED_RENDERER: f64 = 37446.0;
const SHADING_LANGUAGE_VERSION: f64 = 35724.0;
const COMPILE_STATUS: f64 = 35713.0;
const LINK_STATUS: f64 = 35714.0;
const VALIDATE_STATUS: f64 = 35715.0;
const DELETE_STATUS: f64 = 35712.0;
const FRAMEBUFFER_COMPLETE: u32 = 36053;
const SAMPLES: f64 = 32937.0;
const VIEWPORT: f64 = 2978.0;
const FRAGMENT_SHADER: f64 = 35632.0;
const INVALID_ENUM: u32 = 1280;

#[derive(Clone)]
enum Attribute {
    Flag(bool),
    Text(String),
}

pub struct WebGlContext {
    webgl2: bool,
    canvas: ObjId,
    attributes: Vec<(&'static str, Attribute)>,
    extensions: Vec<(String, Option<v8::Global<v8::Object>>)>,
    program: Option<ObjId>,
    viewport: Vec<f64>,
    error: u32,
    drawing_buffer_color_space: String,
    unpack_color_space: String,
}

struct ShaderData {
    kind: f64,
    source: String,
}

struct ProgramData {
    shaders: Vec<ObjId>,
}

struct PrecisionData([f64; 3]);

pub fn create_context<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    owner: ObjId,
    webgl2: bool,
    requested: Option<v8::Local<'s, v8::Object>>,
) -> ObjId {
    let mut attributes: Vec<(&'static str, Attribute)> = vec![
        ("alpha", Attribute::Flag(true)),
        ("antialias", Attribute::Flag(true)),
        ("depth", Attribute::Flag(true)),
        ("desynchronized", Attribute::Flag(false)),
        ("failIfMajorPerformanceCaveat", Attribute::Flag(false)),
        (
            "powerPreference",
            Attribute::Text(recorded().default_power_preference.clone()),
        ),
        ("premultipliedAlpha", Attribute::Flag(true)),
        ("preserveDrawingBuffer", Attribute::Flag(false)),
        ("stencil", Attribute::Flag(false)),
        ("xrCompatible", Attribute::Flag(false)),
    ];
    if let Some(requested) = requested {
        for (name, value) in attributes.iter_mut() {
            let Some(given) =
                get_prop(scope, requested, name).filter(|given| !given.is_undefined())
            else {
                continue;
            };
            *value = match value {
                Attribute::Flag(_) => Attribute::Flag(given.boolean_value(scope)),
                Attribute::Text(_) => Attribute::Text(given.to_rust_string_lossy(scope)),
            };
        }
    }
    let (width, height) = current_size(owner);
    let state = WebGlContext {
        webgl2,
        canvas: owner,
        attributes,
        extensions: Vec::new(),
        program: None,
        viewport: vec![0.0, 0.0, width as f64, height as f64],
        error: 0,
        drawing_buffer_color_space: "srgb".into(),
        unpack_color_space: "srgb".into(),
    };
    let realm = host::realm_of_context(scope);
    let object = host::wrap_new(
        scope,
        Backing::Data(Box::new(state)),
        realm,
        if webgl2 {
            "WebGL2RenderingContext"
        } else {
            "WebGLRenderingContext"
        },
    );
    host::obj_id(scope, object).unwrap_or(0)
}

fn this_context<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    args: &v8::FunctionCallbackArguments<'s>,
) -> Result<ObjId, Throw> {
    let id = host::this_obj(scope, args)?;
    host::data_ref::<WebGlContext, _>(id, |_| ())
        .ok_or_else(|| Throw::Type("Illegal invocation".into()))?;
    Ok(id)
}

fn context_ref<R>(id: ObjId, f: impl FnOnce(&WebGlContext) -> R) -> Result<R, Throw> {
    host::data_ref::<WebGlContext, _>(id, f).ok_or_else(|| Throw::Type("Illegal invocation".into()))
}

fn context_mut<R>(id: ObjId, f: impl FnOnce(&mut WebGlContext) -> R) -> Result<R, Throw> {
    host::data_mut::<WebGlContext, _>(id, f).ok_or_else(|| Throw::Type("Illegal invocation".into()))
}

fn typed_array<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    kind: &str,
    values: &[f64],
) -> v8::Local<'s, v8::Value> {
    let bytes: Vec<u8> = match kind {
        "float32" => values
            .iter()
            .flat_map(|value| (*value as f32).to_le_bytes())
            .collect(),
        "uint32" => values
            .iter()
            .flat_map(|value| to_uint32(*value).to_le_bytes())
            .collect(),
        _ => values
            .iter()
            .flat_map(|value| (to_uint32(*value) as i32).to_le_bytes())
            .collect(),
    };
    let buffer = crate::impls::frames::new_array_buffer(scope, &bytes);
    let array: Option<v8::Local<v8::Value>> = match kind {
        "float32" => v8::Float32Array::new(scope, buffer, 0, values.len()).map(Into::into),
        "uint32" => v8::Uint32Array::new(scope, buffer, 0, values.len()).map(Into::into),
        _ => v8::Int32Array::new(scope, buffer, 0, values.len()).map(Into::into),
    };
    array.unwrap_or_else(|| v8::undefined(scope).into())
}

fn parameter_value<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    value: &serde_json::Value,
) -> v8::Local<'s, v8::Value> {
    if let Some(object) = value.as_object() {
        for kind in ["int32", "float32", "uint32"] {
            if let Some(items) = object.get(kind).and_then(|items| items.as_array()) {
                let numbers: Vec<f64> = items
                    .iter()
                    .map(|item| item.as_f64().unwrap_or(0.0))
                    .collect();
                return typed_array(scope, kind, &numbers);
            }
        }
    }
    json_to_v8(scope, value)
}

fn extension_method<'s, 'i>(
    _scope: &mut v8::PinScope<'s, 'i>,
    _args: v8::FunctionCallbackArguments<'s>,
    mut rv: v8::ReturnValue<'s, v8::Value>,
) {
    rv.set_null();
}

fn build_extension<'s>(scope: &mut v8::PinScope<'s, '_>, name: &str) -> v8::Local<'s, v8::Object> {
    let object = v8::Object::new(scope);
    let tag_key = v8::Symbol::get_to_string_tag(scope);
    let tag = v8_str(scope, name);
    object.define_own_property(
        scope,
        tag_key.into(),
        tag.into(),
        v8::PropertyAttribute::DONT_ENUM | v8::PropertyAttribute::READ_ONLY,
    );
    let shape = interface_file().extensions.get(name);
    let mut constants: Vec<(String, f64)> = shape
        .map(|shape| shape.constants.0.clone())
        .unwrap_or_default();
    for (constant, value) in recorded()
        .extra_extension_constants
        .get(name)
        .map(|extra| extra.0.as_slice())
        .unwrap_or_default()
    {
        match constants
            .iter_mut()
            .find(|(existing, _)| existing == constant)
        {
            Some(entry) => entry.1 = *value,
            None => constants.push((constant.clone(), *value)),
        }
    }
    for (constant, value) in constants {
        let key = v8_str(scope, &constant);
        let number = v8::Number::new(scope, value);
        object.define_own_property(
            scope,
            key.into(),
            number.into(),
            v8::PropertyAttribute::READ_ONLY | v8::PropertyAttribute::DONT_DELETE,
        );
    }
    for method in shape
        .map(|shape| shape.methods.as_slice())
        .unwrap_or_default()
    {
        if let Some(function) = v8::Function::builder(extension_method)
            .length(0)
            .build(scope)
        {
            let function_name = v8_str(scope, method);
            function.set_name(function_name);
            let key = v8_str(scope, method);
            object.define_own_property(
                scope,
                key.into(),
                function.into(),
                v8::PropertyAttribute::NONE,
            );
        }
    }
    object
}

fn context_data(webgl2: bool) -> &'static ContextData {
    if webgl2 {
        &recorded().webgl2
    } else {
        &recorded().webgl
    }
}

fn extension_object<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    id: ObjId,
    name: &str,
) -> Result<v8::Local<'s, v8::Value>, Throw> {
    let (webgl2, existing) = context_ref(id, |state| {
        (
            state.webgl2,
            state
                .extensions
                .iter()
                .find(|(enabled, _)| enabled == name)
                .map(|(_, object)| object.clone()),
        )
    })?;
    if let Some(object) = existing {
        return Ok(match object {
            Some(object) => v8::Local::new(scope, &object).into(),
            None => v8::null(scope).into(),
        });
    }
    let lower = name.to_lowercase();
    let supported = context_data(webgl2)
        .extensions
        .iter()
        .find(|candidate| candidate.to_lowercase() == lower)
        .cloned();
    if let Some(supported) = &supported {
        let enabled = context_ref(id, |state| {
            state
                .extensions
                .iter()
                .find(|(enabled, _)| enabled == supported)
                .and_then(|(_, object)| object.clone())
        })?;
        if let Some(object) = enabled {
            return Ok(v8::Local::new(scope, &object).into());
        }
    }
    let object = supported
        .as_deref()
        .map(|supported| build_extension(scope, supported));
    let stored = object.map(|object| v8::Global::new(scope, object));
    let key = supported.unwrap_or_else(|| name.to_string());
    context_mut(id, |state| state.extensions.push((key, stored)))?;
    Ok(match object {
        Some(object) => object.into(),
        None => v8::null(scope).into(),
    })
}

fn creator(method: &str) -> Option<&'static str> {
    Some(match method {
        "createBuffer" => "WebGLBuffer",
        "createTexture" => "WebGLTexture",
        "createFramebuffer" => "WebGLFramebuffer",
        "createRenderbuffer" => "WebGLRenderbuffer",
        "createVertexArray" => "WebGLVertexArrayObject",
        "createQuery" => "WebGLQuery",
        "createSampler" => "WebGLSampler",
        "createTransformFeedback" => "WebGLTransformFeedback",
        "getUniformLocation" => "WebGLUniformLocation",
        "fenceSync" => "WebGLSync",
        _ => return None,
    })
}

fn get_parameter<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    id: ObjId,
    name: f64,
) -> Result<v8::Local<'s, v8::Value>, Throw> {
    let (webgl2, viewport, enabled) = context_ref(id, |state| {
        (
            state.webgl2,
            state.viewport.clone(),
            state
                .extensions
                .iter()
                .filter(|(_, object)| object.is_some())
                .map(|(name, _)| name.clone())
                .collect::<Vec<_>>(),
        )
    })?;
    let data = context_data(webgl2);
    if name == VERSION {
        return Ok(v8_str(scope, &data.version).into());
    }
    if name == SHADING_LANGUAGE_VERSION {
        return Ok(v8_str(scope, &data.shading_language_version).into());
    }
    if name == VIEWPORT {
        return Ok(typed_array(scope, "int32", &viewport));
    }
    let key = js_number(name);
    if name == UNMASKED_RENDERER
        && let Some(renderer) = crate::identity::active_renderer()
    {
        return Ok(v8_str(scope, &renderer).into());
    }
    if let Some(value) = data.parameters.get(&key) {
        return Ok(parameter_value(scope, value));
    }
    for (extension, values) in &data.extension_parameters.0 {
        if let Some(value) = values.get(&key).filter(|_| enabled.contains(extension)) {
            if name == UNMASKED_RENDERER
                && let Some(renderer) = crate::identity::active_renderer()
            {
                return Ok(v8_str(scope, &renderer).into());
            }
            return Ok(parameter_value(scope, value));
        }
    }
    context_mut(id, |state| state.error = INVALID_ENUM)?;
    Ok(v8::null(scope).into())
}

fn read_pixels<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    args: &v8::FunctionCallbackArguments<'s>,
    id: ObjId,
) -> Result<(), Throw> {
    let mut rect = Vec::new();
    for index in 0..4 {
        rect.push(js_number(number_of(scope, args.get(index))?));
    }
    let target = args.get(6);
    let Some(out) = as_object(scope, target) else {
        return Ok(());
    };
    let length = get_prop(scope, out, "length").ok_or(Throw::Pending)?;
    if !length.is_number() {
        return Ok(());
    }
    let length = length.number_value(scope).unwrap_or(0.0);
    let program = context_ref(id, |state| state.program)?;
    let shaders = program
        .and_then(|program| host::data_ref::<ProgramData, _>(program, |data| data.shaders.clone()))
        .unwrap_or_default();
    let sources: Vec<String> = shaders
        .iter()
        .filter_map(|shader| {
            host::data_ref::<ShaderData, _>(*shader, |data| {
                (data.kind == FRAGMENT_SHADER).then(|| data.source.clone())
            })
            .flatten()
        })
        .collect();
    let digest = Sha256::digest(sources.join("\n").as_bytes());
    let hash: String = digest
        .iter()
        .take(16)
        .map(|byte| format!("{byte:02x}"))
        .collect();
    let key = format!("{hash}|{}", rect.join(","));
    let Some(pixels) = recorded_shader_pixels(&key) else {
        return Ok(());
    };
    let count = (length.max(0.0) as usize).min(pixels.len());
    for (index, pixel) in pixels.iter().take(count).enumerate() {
        let value = v8::Number::new(scope, *pixel as f64);
        out.set_index(scope, index as u32, value.into());
    }
    Ok(())
}

h!(webgl_method(scope, args, rv) {
  let id = this_context(scope, args)?;
  let method = member_name(args);
  let webgl2 = context_ref(id, |state| state.webgl2)?;
  let data = context_data(webgl2);
  let realm = host::realm_of_context(scope);
  match method.as_str() {
    "getContextAttributes" => {
      let attributes = context_ref(id, |state| state.attributes.clone())?;
      let object = v8::Object::new(scope);
      for (name, value) in attributes {
        let value: v8::Local<v8::Value> = match value {
          Attribute::Flag(flag) => v8::Boolean::new(scope, flag).into(),
          Attribute::Text(text) => v8_str(scope, &text).into(),
        };
        set_prop(scope, object, name, value);
      }
      rv.set(object.into());
    }
    "isContextLost" => rv.set_bool(false),
    "getSupportedExtensions" => rv.set(string_array(scope, &data.extensions).into()),
    "getExtension" => {
      let name = string_of(scope, args.get(0))?;
      let value = extension_object(scope, id, &name)?;
      rv.set(value);
    }
    "getParameter" => {
      let name = number_of(scope, args.get(0))?;
      let value = get_parameter(scope, id, name)?;
      rv.set(value);
    }
    "getShaderPrecisionFormat" => {
      let shader_type = js_number(number_of(scope, args.get(0))?);
      let precision_type = js_number(number_of(scope, args.get(1))?);
      match data.precision.get(&shader_type).and_then(|formats| formats.get(&precision_type)) {
        Some(values) => {
          let values = [0, 1, 2].map(|index| values.get(index).copied().unwrap_or(0.0));
          let object = host::wrap_new(scope, Backing::Data(Box::new(PrecisionData(values))), realm, "WebGLShaderPrecisionFormat");
          rv.set(object.into());
        }
        None => rv.set_null(),
      }
    }
    "getError" => {
      let error = context_mut(id, |state| std::mem::take(&mut state.error))?;
      rv.set_uint32(error);
    }
    "createShader" => {
      let kind = number_of(scope, args.get(0))?;
      let object = host::wrap_new(scope, Backing::Data(Box::new(ShaderData { kind, source: String::new() })), realm, "WebGLShader");
      rv.set(object.into());
    }
    "shaderSource" => {
      let shader = object_id(scope, args.get(0));
      let source = string_of(scope, args.get(1))?;
      if let Some(shader) = shader {
        host::data_mut::<ShaderData, _>(shader, |data| data.source = source);
      }
    }
    "getShaderSource" => {
      let shader = object_id(scope, args.get(0));
      match shader.and_then(|shader| host::data_ref::<ShaderData, _>(shader, |data| data.source.clone())) {
        Some(source) => rv.set(v8_str(scope, &source).into()),
        None => rv.set_null(),
      }
    }
    "getShaderParameter" => {
      let name = number_of(scope, args.get(1))?;
      if name == COMPILE_STATUS {
        rv.set_bool(true);
      } else if name == DELETE_STATUS {
        rv.set_bool(false);
      } else {
        rv.set_null();
      }
    }
    "getShaderInfoLog" | "getProgramInfoLog" => rv.set(v8_str(scope, "").into()),
    "createProgram" => {
      let object = host::wrap_new(scope, Backing::Data(Box::new(ProgramData { shaders: Vec::new() })), realm, "WebGLProgram");
      rv.set(object.into());
    }
    "attachShader" => {
      let program = object_id(scope, args.get(0));
      let shader = object_id(scope, args.get(1));
      if let (Some(program), Some(shader)) = (program, shader) {
        host::data_mut::<ProgramData, _>(program, |data| data.shaders.push(shader));
      }
    }
    "getProgramParameter" => {
      let name = number_of(scope, args.get(1))?;
      if name == LINK_STATUS || name == VALIDATE_STATUS {
        rv.set_bool(true);
      } else if name == DELETE_STATUS {
        rv.set_bool(false);
      } else {
        rv.set_int32(0);
      }
    }
    "useProgram" => {
      let program = object_id(scope, args.get(0));
      context_mut(id, |state| state.program = program)?;
    }
    "getAttribLocation" => rv.set_int32(0),
    "viewport" => {
      let mut viewport = Vec::new();
      for index in 0..args.length().min(4) {
        viewport.push(number_of(scope, args.get(index))?);
      }
      context_mut(id, |state| state.viewport = viewport)?;
    }
    "checkFramebufferStatus" => rv.set_uint32(FRAMEBUFFER_COMPLETE),
    "getInternalformatParameter" => {
      let format = js_number(number_of(scope, args.get(1))?);
      let name = number_of(scope, args.get(2))?;
      let samples = data.renderbuffer_samples.as_ref().and_then(|samples| samples.get(&format)).cloned().flatten();
      let values = if name == SAMPLES { samples.unwrap_or_default() } else { Vec::new() };
      rv.set(typed_array(scope, "int32", &values));
    }
    "readPixels" => read_pixels(scope, args, id)?,
    other => {
      if let Some(created) = creator(other) {
        let object = host::wrap_new(scope, Backing::Plain, realm, created);
        rv.set(object.into());
      } else if other.starts_with("is") {
        rv.set_bool(false);
      } else if other.starts_with("get") {
        rv.set_null();
      } else {
        rv.set_undefined();
      }
    }
  }
  Ok(())
});

h!(webgl_canvas(scope, args, rv) {
  let id = this_context(scope, args)?;
  let canvas = context_ref(id, |state| state.canvas)?;
  let value = owner_value(scope, canvas);
  rv.set(value);
  Ok(())
});

h!(drawing_buffer_width(scope, args, rv) {
  let id = this_context(scope, args)?;
  let canvas = context_ref(id, |state| state.canvas)?;
  rv.set_uint32(current_size(canvas).0);
  Ok(())
});

h!(drawing_buffer_height(scope, args, rv) {
  let id = this_context(scope, args)?;
  let canvas = context_ref(id, |state| state.canvas)?;
  rv.set_uint32(current_size(canvas).1);
  Ok(())
});

h!(color_space(scope, args, rv) {
  let id = this_context(scope, args)?;
  let unpack = member_name(args) == "unpackColorSpace";
  let value = context_ref(id, |state| if unpack { state.unpack_color_space.clone() } else { state.drawing_buffer_color_space.clone() })?;
  set_str(scope, rv, &value)
});

h!(set_color_space(scope, args, rv) {
  let id = this_context(scope, args)?;
  let unpack = member_name(args) == "unpackColorSpace";
  let value = string_of(scope, args.get(0))?;
  if value == "srgb" || value == "display-p3" {
    context_mut(id, |state| if unpack { state.unpack_color_space = value } else { state.drawing_buffer_color_space = value })?;
  }
  Ok(())
});

h!(precision_field(scope, args, rv) {
  let id = host::this_obj(scope, args)?;
  let index = match member_name(args).as_str() {
    "rangeMin" => 0,
    "rangeMax" => 1,
    _ => 2,
  };
  let value = host::data_ref::<PrecisionData, _>(id, |data| data.0[index]).ok_or_else(|| Throw::Type("Illegal invocation".into()))?;
  rv.set_double(value);
  Ok(())
});

fn is_gpu<'s>(scope: &mut v8::PinScope<'s, '_>, args: &v8::FunctionCallbackArguments<'s>) -> bool {
    let Ok(id) = host::this_obj(scope, args) else {
        return false;
    };
    let realm = crate::impls::window::singleton_realm(id);
    with(|host| {
        host.realms
            .get(realm as usize)
            .and_then(|realm| realm.singletons.get("gpu").copied())
    }) == Some(id)
}

h!(gpu_request_adapter(scope, args, rv) {
  if !is_gpu(scope, args) {
    rv.set(rejected(scope, Throw::Type("Illegal invocation".into())));
    return Ok(());
  }
  let adapter: v8::Local<v8::Value> = if recorded_gpu("adapter").is_some_and(|adapter| adapter.is_object()) {
    let realm = crate::impls::window::realm_for_receiver(scope, args);
    crate::impls::window::singleton(scope, realm, "gpuAdapter", "GPUAdapter", || Backing::Plain).into()
  } else {
    v8::null(scope).into()
  };
  rv.set(resolved(scope, adapter));
  Ok(())
});

fn recorded_gpu(key: &str) -> Option<&'static serde_json::Value> {
    crate::machine::value("gpu")
        .and_then(|gpu| gpu.get(key))
        .filter(|value| !value.is_null())
}

fn recorded_adapter(key: &str) -> Option<&'static serde_json::Value> {
    recorded_gpu("adapter").and_then(|adapter| adapter.get(key))
}

struct FeatureSet(Vec<String>);

fn feature_names(list: Option<&'static serde_json::Value>) -> Vec<String> {
    list.and_then(|value| value.as_array())
        .map(|items| {
            items
                .iter()
                .filter_map(|item| item.as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default()
}

h!(gpu_adapter_member(scope, args, rv) {
  host::this_obj(scope, args)?;
  let realm = crate::impls::window::realm_for_receiver(scope, args);
  let object = match member_name(args).as_str() {
    "info" => crate::impls::window::singleton(scope, realm, "gpuAdapterInfo", "GPUAdapterInfo", || Backing::Plain),
    "limits" => crate::impls::window::singleton(scope, realm, "gpuLimits", "GPUSupportedLimits", || Backing::Plain),
    _ => crate::impls::window::singleton(scope, realm, "gpuFeatures", "GPUSupportedFeatures", || Backing::Data(Box::new(FeatureSet(feature_names(recorded_adapter("features")))))),
  };
  rv.set(object.into());
  Ok(())
});

h!(gpu_request_device(scope, args, rv) {
  rv.set(rejected(scope, Throw::Dom("OperationError", "Failed to execute 'requestDevice' on 'GPUAdapter': The device could not be created.".into())));
  Ok(())
});

fn set_json<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    rv: &mut v8::ReturnValue<'s, v8::Value>,
    value: Option<&serde_json::Value>,
) {
    match value {
        Some(serde_json::Value::String(text)) => rv.set(v8_str(scope, text).into()),
        Some(serde_json::Value::Number(number)) => rv.set_double(number.as_f64().unwrap_or(0.0)),
        Some(serde_json::Value::Bool(flag)) => rv.set_bool(*flag),
        _ => rv.set_undefined(),
    }
}

h!(gpu_info_value(scope, args, rv) {
  host::this_obj(scope, args)?;
  let name = member_name(args);
  set_json(scope, rv, recorded_adapter("info").and_then(|info| info.get(name.as_str())));
  Ok(())
});

h!(gpu_limit_value(scope, args, rv) {
  host::this_obj(scope, args)?;
  let name = member_name(args);
  set_json(scope, rv, recorded_adapter("limits").and_then(|limits| limits.get(name.as_str())));
  Ok(())
});

fn feature_set<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    args: &v8::FunctionCallbackArguments<'s>,
) -> Result<v8::Local<'s, v8::Set>, Throw> {
    let names = host::this_data::<FeatureSet, _>(scope, args, |set| set.0.clone())?;
    let set = v8::Set::new(scope);
    for name in names {
        let value = v8_str(scope, &name).into();
        set.add(scope, value);
    }
    Ok(set)
}

h!(feature_size(scope, args, rv) {
  let set = feature_set(scope, args)?;
  rv.set_double(set.size() as f64);
  Ok(())
});

h!(feature_has(scope, args, rv) {
  let set = feature_set(scope, args)?;
  let wanted = args.get(0).to_rust_string_lossy(scope);
  let wanted = v8_str(scope, &wanted).into();
  rv.set_bool(set.has(scope, wanted).unwrap_or(false));
  Ok(())
});

h!(feature_iterate(scope, args, rv) {
  let set = feature_set(scope, args)?;
  let method = match member_name(args).as_str() {
    "entries" => "entries",
    "keys" => "keys",
    _ => "values",
  };
  let key = v8_str(scope, method).into();
  let function = set.get(scope, key).and_then(|value| v8::Local::<v8::Function>::try_from(value).ok()).ok_or_else(|| Throw::Type("Illegal invocation".into()))?;
  let iterator = function.call(scope, set.into(), &[]).ok_or_else(|| Throw::Type("Illegal invocation".into()))?;
  rv.set(iterator);
  Ok(())
});

h!(feature_for_each(scope, args, rv) {
  let set = feature_set(scope, args)?;
  let callback = v8::Local::<v8::Function>::try_from(args.get(0)).map_err(|_| Throw::Type("Failed to execute 'forEach' on 'GPUSupportedFeatures': The callback provided as parameter 1 is not a function.".into()))?;
  let receiver = args.get(1);
  let values = set.as_array(scope);
  for index in 0..values.length() {
    let value = values.get_index(scope, index).unwrap_or_else(|| v8::undefined(scope).into());
    callback.call(scope, receiver, &[value, value, args.this().into()]);
  }
  rv.set_undefined();
  Ok(())
});

h!(gpu_preferred_format(scope, args, rv) {
  if !is_gpu(scope, args) {
    return Err(Throw::Type("Illegal invocation".into()));
  }
  set_str(scope, rv, recorded_gpu("preferredFormat").and_then(|value| value.as_str()).unwrap_or("bgra8unorm"))
});

h!(gpu_wgsl_features(scope, args, rv) {
  if !is_gpu(scope, args) {
    return Err(Throw::Type("Illegal invocation".into()));
  }
  if recorded_gpu("wgslFeatures").is_some() {
    let realm = crate::impls::window::realm_for_receiver(scope, args);
    let object = crate::impls::window::singleton(scope, realm, "gpuWgsl", "WGSLLanguageFeatures", || Backing::Data(Box::new(FeatureSet(feature_names(recorded_gpu("wgslFeatures"))))));
    rv.set(object.into());
  } else {
    rv.set_undefined();
  }
  Ok(())
});

pub fn entries() -> Vec<Entry> {
    use Kind::*;
    let mut list: Vec<Entry> = Vec::new();
    for iface in ["WebGLRenderingContext", "WebGL2RenderingContext"] {
        if let Some(shape) = crate::shape::shape().interfaces.get(iface) {
            for prop in &shape.proto {
                let name = prop.name();
                if matches!(prop.2, crate::shape::Info::Func(_))
                    && name != "constructor"
                    && !name.starts_with("@@")
                {
                    list.push((iface, name, Method, webgl_method));
                }
            }
        }
        list.extend([
            (
                iface,
                "canvas",
                Get,
                webgl_canvas as crate::bindings::Handler,
            ),
            (iface, "drawingBufferWidth", Get, drawing_buffer_width),
            (iface, "drawingBufferHeight", Get, drawing_buffer_height),
            (iface, "drawingBufferColorSpace", Get, color_space),
            (iface, "drawingBufferColorSpace", Set, set_color_space),
            (iface, "unpackColorSpace", Get, color_space),
            (iface, "unpackColorSpace", Set, set_color_space),
        ]);
    }
    for field in ["rangeMin", "rangeMax", "precision"] {
        list.push(("WebGLShaderPrecisionFormat", field, Get, precision_field));
    }
    list.extend([
        (
            "GPU",
            "requestAdapter",
            Method,
            gpu_request_adapter as crate::bindings::Handler,
        ),
        (
            "GPU",
            "getPreferredCanvasFormat",
            Method,
            gpu_preferred_format,
        ),
        ("GPU", "wgslLanguageFeatures", Get, gpu_wgsl_features),
        ("GPUAdapter", "info", Get, gpu_adapter_member),
        ("GPUAdapter", "features", Get, gpu_adapter_member),
        ("GPUAdapter", "limits", Get, gpu_adapter_member),
        ("GPUAdapter", "requestDevice", Method, gpu_request_device),
        ("GPUAdapterInfo", "*", Get, gpu_info_value),
        ("GPUSupportedLimits", "*", Get, gpu_limit_value),
        ("GPUSupportedFeatures", "size", Get, feature_size),
        ("GPUSupportedFeatures", "has", Method, feature_has),
        ("GPUSupportedFeatures", "values", Method, feature_iterate),
        ("GPUSupportedFeatures", "keys", Method, feature_iterate),
        ("GPUSupportedFeatures", "entries", Method, feature_iterate),
        (
            "GPUSupportedFeatures",
            "@@iterator",
            Method,
            feature_iterate,
        ),
        ("GPUSupportedFeatures", "forEach", Method, feature_for_each),
        ("WGSLLanguageFeatures", "size", Get, feature_size),
        ("WGSLLanguageFeatures", "has", Method, feature_has),
        ("WGSLLanguageFeatures", "values", Method, feature_iterate),
        ("WGSLLanguageFeatures", "keys", Method, feature_iterate),
        ("WGSLLanguageFeatures", "entries", Method, feature_iterate),
        (
            "WGSLLanguageFeatures",
            "@@iterator",
            Method,
            feature_iterate,
        ),
        ("WGSLLanguageFeatures", "forEach", Method, feature_for_each),
    ]);
    list
}
