use super::util::*;
use crate::bindings::{Kind, Throw, v8_str};
use crate::dom::RealmId;
use crate::h;
use crate::host::{self, Backing, dom, with};
use crate::impls::Entry;
use std::cell::RefCell;
use std::collections::HashMap;

thread_local! {
  static DEFAULT_POLICIES: RefCell<HashMap<RealmId, v8::Global<v8::Object>>> = RefCell::new(HashMap::new());
  static POLICY_NAMES: RefCell<HashMap<RealmId, Vec<String>>> = RefCell::new(HashMap::new());
}

#[derive(Clone)]
pub struct DocumentPolicy {
    pub allows_eval: bool,
    pub requires_trusted_types: bool,
    pub policy_names: Option<Vec<String>>,
}

fn csp_directives(content: &str) -> Vec<(String, Vec<String>)> {
    let mut directives: Vec<(String, Vec<String>)> = Vec::new();
    for part in content.split(';') {
        let mut words = part.split_whitespace();
        let Some(name) = words.next() else { continue };
        let name = name.to_lowercase();
        if directives.iter().any(|(existing, _)| *existing == name) {
            continue;
        }
        directives.push((name, words.map(str::to_string).collect()));
    }
    directives
}

pub fn document_policy(realm: RealmId) -> DocumentPolicy {
    let mut result = DocumentPolicy {
        allows_eval: true,
        requires_trusted_types: false,
        policy_names: None,
    };
    let Some((doc, url, parent)) = with(|host| {
        host.realms
            .get(realm as usize)
            .map(|state| (state.doc, state.url.clone(), state.parent))
    }) else {
        return result;
    };
    if let Some(parent) = parent.filter(|parent| url.starts_with("about:") && *parent != realm) {
        result = document_policy(parent);
    }
    let contents: Vec<String> = dom(|dom| {
        dom.descendants(doc)
            .into_iter()
            .filter(|id| {
                dom.node(*id).is_html("meta")
                    && dom
                        .attr(*id, "http-equiv")
                        .map(|value| value.eq_ignore_ascii_case("content-security-policy"))
                        .unwrap_or(false)
            })
            .map(|id| dom.attr(id, "content").unwrap_or("").to_string())
            .collect()
    });
    for content in contents {
        let directives = csp_directives(&content);
        let find = |name: &str| {
            directives
                .iter()
                .find(|(existing, _)| existing == name)
                .map(|(_, values)| values)
        };
        if let Some(sources) = find("script-src").or_else(|| find("default-src"))
            && !sources
                .iter()
                .any(|source| source.to_lowercase() == "'unsafe-eval'")
        {
            result.allows_eval = false;
        }
        if find("require-trusted-types-for")
            .map(|values| {
                values
                    .iter()
                    .any(|value| value.to_lowercase() == "'script'")
            })
            .unwrap_or(false)
        {
            result.requires_trusted_types = true;
        }
        if let Some(names) = find("trusted-types") {
            result.policy_names = Some(match result.policy_names.take() {
                Some(existing) => existing
                    .into_iter()
                    .filter(|name| names.contains(name) || names.iter().any(|entry| entry == "*"))
                    .collect(),
                None => names.clone(),
            });
        }
    }
    result
}

fn default_policy_of<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    realm: RealmId,
) -> Option<v8::Local<'s, v8::Object>> {
    DEFAULT_POLICIES.with(|policies| {
        policies
            .borrow()
            .get(&realm)
            .map(|policy| v8::Local::new(scope, policy))
    })
}

pub fn convert_with_default_policy<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    realm: RealmId,
    kind: &str,
    value: &str,
    sink: &str,
) -> Result<Option<String>, Throw> {
    let Some(policy) = default_policy_of(scope, realm) else {
        return Ok(None);
    };
    let Some(id) = host::obj_id(scope, policy) else {
        return Ok(None);
    };
    let Some(rules) = host::data_ref::<PolicyData, _>(id, |data| v8::Global::clone(&data.rules))
    else {
        return Ok(None);
    };
    let rules = v8::Local::new(scope, &rules);
    let method = match kind {
        "TrustedHTML" => "createHTML",
        "TrustedScript" => "createScript",
        _ => "createScriptURL",
    };
    let Some(rules) = crate::impls::canvas::as_object(scope, rules) else {
        return Ok(None);
    };
    let Some(callback) = get_prop(scope, rules, method)
        .and_then(|value| v8::Local::<v8::Function>::try_from(value).ok())
    else {
        return Ok(None);
    };
    let arguments: [v8::Local<v8::Value>; 3] = [
        v8_str(scope, value).into(),
        v8_str(scope, kind).into(),
        v8_str(scope, sink).into(),
    ];
    let undefined = v8::undefined(scope).into();
    let result = callback
        .call(scope, undefined, &arguments)
        .ok_or(Throw::Pending)?;
    if result.is_null_or_undefined() {
        return Ok(None);
    }
    host::to_string(scope, result).map(Some)
}

pub fn sink_text<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    value: v8::Local<'s, v8::Value>,
    kind: &'static str,
    sink: &str,
    operation: bool,
) -> Result<String, Throw> {
    if let Some(text) = trusted_text(scope, value, kind) {
        return Ok(text);
    }
    let text = host::to_string(scope, value)?;
    let realm = host::realm_of_context(scope);
    if !document_policy(realm).requires_trusted_types {
        return Ok(text);
    }
    if let Some(converted) = convert_with_default_policy(scope, realm, kind, &text, sink)? {
        return Ok(converted);
    }
    let (iface, member) = sink.split_once(' ').unwrap_or((sink, ""));
    let action = if operation {
        format!("Failed to execute '{member}' on '{iface}'")
    } else {
        format!("Failed to set the '{member}' property on '{iface}'")
    };
    Err(Throw::Type(format!(
        "{action}: This document requires '{kind}' assignment."
    )))
}

pub struct TrustedValue {
    pub kind: &'static str,
    pub text: String,
}

pub struct PolicyData {
    pub name: String,
    pub rules: v8::Global<v8::Value>,
}

fn trusted<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    kind: &'static str,
    text: String,
) -> v8::Local<'s, v8::Object> {
    let realm = host::realm_of_context(scope);
    host::wrap_new(
        scope,
        Backing::Data(Box::new(TrustedValue { kind, text })),
        realm,
        kind,
    )
}

pub fn trusted_text<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    value: v8::Local<'s, v8::Value>,
    kind: &str,
) -> Option<String> {
    if !value.is_object() {
        return None;
    }
    let object = value.to_object(scope)?;
    let id = host::obj_id(scope, object)?;
    host::data_ref::<TrustedValue, _>(id, |trusted| {
        (trusted.kind == kind).then(|| trusted.text.clone())
    })
    .flatten()
}

h!(create_policy(scope, args, rv) {
  need(args, 1, "createPolicy", "TrustedTypePolicyFactory")?;
  let name = arg_string(scope, args, 0)?;
  let rules = if args.length() > 1 { args.get(1) } else { v8::undefined(scope).into() };
  let realm = host::realm_of_context(scope);
  let allowed = document_policy(realm).policy_names;
  if let Some(allowed) = &allowed
    && !allowed.iter().any(|entry| entry == "*" || *entry == name) {
      return Err(Throw::Type(format!("Failed to execute 'createPolicy' on 'TrustedTypePolicyFactory': Policy \"{name}\" disallowed.")));
    }
  let exists = POLICY_NAMES.with(|names| names.borrow().get(&realm).map(|list| list.contains(&name)).unwrap_or(false));
  let duplicates_allowed = allowed.as_ref().map(|allowed| allowed.iter().any(|entry| entry == "'allow-duplicates'")).unwrap_or(true);
  if exists && (!duplicates_allowed || name == "default") {
    return Err(Throw::Type(format!("Failed to execute 'createPolicy' on 'TrustedTypePolicyFactory': Policy with name \"{name}\" already exists.")));
  }
  POLICY_NAMES.with(|names| names.borrow_mut().entry(realm).or_default().push(name.clone()));
  let data = PolicyData { name: name.clone(), rules: v8::Global::new(scope, rules) };
  let object = host::wrap_new(scope, Backing::Data(Box::new(data)), realm, "TrustedTypePolicy");
  if name == "default" {
    let global = v8::Global::new(scope, object);
    DEFAULT_POLICIES.with(|policies| policies.borrow_mut().insert(realm, global));
  }
  rv.set(object.into());
  Ok(())
});

fn create<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    args: &v8::FunctionCallbackArguments<'s>,
    rv: &mut v8::ReturnValue<'s, v8::Value>,
    method: &str,
    kind: &'static str,
) -> crate::bindings::Res {
    let (name, rules) = host::this_data::<PolicyData, _>(scope, args, |data| {
        (data.name.clone(), v8::Global::clone(&data.rules))
    })?;
    let rules = v8::Local::new(scope, &rules);
    let callback = crate::impls::canvas::as_object(scope, rules)
        .and_then(|object| get_prop(scope, object, method))
        .filter(|value| value.is_function());
    let Some(callback) = callback else {
        return Err(Throw::Type(format!(
            "Failed to execute '{method}' on 'TrustedTypePolicy': Policy {name}'s TrustedTypePolicyOptions did not specify a '{method}' member."
        )));
    };
    let input = if args.length() > 0 {
        arg_string(scope, args, 0)?
    } else {
        "undefined".to_string()
    };
    let mut values: Vec<v8::Local<v8::Value>> = vec![v8_str(scope, &input).into()];
    for index in 1..args.length() {
        values.push(args.get(index));
    }
    let function = v8::Local::<v8::Function>::try_from(callback).map_err(|_| Throw::Pending)?;
    let undefined = v8::undefined(scope).into();
    let result = function
        .call(scope, undefined, &values)
        .ok_or(Throw::Pending)?;
    let text = if result.is_null_or_undefined() {
        String::new()
    } else {
        host::to_string(scope, result)?
    };
    rv.set(trusted(scope, kind, text).into());
    Ok(())
}

h!(create_html(scope, args, rv) {
  create(scope, args, rv, "createHTML", "TrustedHTML")
});

h!(create_script(scope, args, rv) {
  create(scope, args, rv, "createScript", "TrustedScript")
});

h!(create_script_url(scope, args, rv) {
  create(scope, args, rv, "createScriptURL", "TrustedScriptURL")
});

h!(policy_name(scope, args, rv) {
  let name = host::this_data::<PolicyData, _>(scope, args, |data| data.name.clone())?;
  set_str(scope, rv, &name)
});

h!(value_text(scope, args, rv) {
  let text = host::this_data::<TrustedValue, _>(scope, args, |value| value.text.clone())?;
  set_str(scope, rv, &text)
});

macro_rules! is_kind {
  ($name:ident, $kind:expr) => {
    h!($name(scope, args, rv) {
      let found = trusted_text(scope, args.get(0), $kind).is_some();
      rv.set_bool(found);
      Ok(())
    });
  };
}

is_kind!(is_html, "TrustedHTML");
is_kind!(is_script, "TrustedScript");
is_kind!(is_script_url, "TrustedScriptURL");

h!(empty_html(scope, args, rv) {
  rv.set(trusted(scope, "TrustedHTML", String::new()).into());
  Ok(())
});

h!(empty_script(scope, args, rv) {
  rv.set(trusted(scope, "TrustedScript", String::new()).into());
  Ok(())
});

h!(default_policy(scope, args, rv) {
  let realm = host::realm_of_context(scope);
  match default_policy_of(scope, realm) {
    Some(policy) => rv.set(policy.into()),
    None => rv.set_null(),
  }
  Ok(())
});

h!(null_result(scope, args, rv) {
  rv.set_null();
  Ok(())
});

pub fn modify_code_generation<'s, 'i>(
    scope: &mut v8::PinScope<'s, 'i>,
    source: v8::Local<'s, v8::Value>,
    _is_code_like: bool,
) -> v8::ModifyCodeGenerationFromStringsResult<'s> {
    let refused = v8::ModifyCodeGenerationFromStringsResult {
        codegen_allowed: false,
        modified_source: None,
    };
    let trusted = trusted_text(scope, source, "TrustedScript");
    if trusted.is_none() && !source.is_string() {
        return v8::ModifyCodeGenerationFromStringsResult {
            codegen_allowed: true,
            modified_source: None,
        };
    }
    let realm = host::realm_of_context(scope);
    let policy = document_policy(realm);
    let mut text = trusted.clone();
    if trusted.is_none() && policy.requires_trusted_types {
        let input = source.to_rust_string_lossy(scope);
        let converted = {
            v8::tc_scope!(let tc, scope);
            let converted = convert_with_default_policy(tc, realm, "TrustedScript", &input, "eval");
            if tc.has_caught() {
                tc.reset();
            }
            converted
        };
        match converted {
            Ok(Some(converted)) if converted == input => {}
            Ok(Some(converted)) => text = Some(converted),
            _ => return refused,
        }
    }
    if !policy.allows_eval {
        return refused;
    }
    match text {
        Some(text) => v8::ModifyCodeGenerationFromStringsResult {
            codegen_allowed: true,
            modified_source: Some(v8_str(scope, &text)),
        },
        None => v8::ModifyCodeGenerationFromStringsResult {
            codegen_allowed: true,
            modified_source: None,
        },
    }
}

pub fn entries() -> Vec<Entry> {
    use Kind::*;
    vec![
        (
            "TrustedTypePolicyFactory",
            "createPolicy",
            Method,
            create_policy,
        ),
        ("TrustedTypePolicyFactory", "isHTML", Method, is_html),
        ("TrustedTypePolicyFactory", "isScript", Method, is_script),
        (
            "TrustedTypePolicyFactory",
            "isScriptURL",
            Method,
            is_script_url,
        ),
        ("TrustedTypePolicyFactory", "emptyHTML", Get, empty_html),
        ("TrustedTypePolicyFactory", "emptyScript", Get, empty_script),
        (
            "TrustedTypePolicyFactory",
            "defaultPolicy",
            Get,
            default_policy,
        ),
        (
            "TrustedTypePolicyFactory",
            "getAttributeType",
            Method,
            null_result,
        ),
        (
            "TrustedTypePolicyFactory",
            "getPropertyType",
            Method,
            null_result,
        ),
        ("TrustedTypePolicy", "name", Get, policy_name),
        ("TrustedTypePolicy", "createHTML", Method, create_html),
        ("TrustedTypePolicy", "createScript", Method, create_script),
        (
            "TrustedTypePolicy",
            "createScriptURL",
            Method,
            create_script_url,
        ),
        ("TrustedHTML", "toString", Method, value_text),
        ("TrustedHTML", "toJSON", Method, value_text),
        ("TrustedScript", "toString", Method, value_text),
        ("TrustedScript", "toJSON", Method, value_text),
        ("TrustedScriptURL", "toString", Method, value_text),
        ("TrustedScriptURL", "toJSON", Method, value_text),
    ]
}
