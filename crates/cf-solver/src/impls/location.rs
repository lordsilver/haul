use super::util::*;
use crate::bindings::{Kind, Throw};
use crate::dom::RealmId;
use crate::h;
use crate::host::{self, Backing, dom_mut, with};
use crate::impls::Entry;
use url::Url;

pub fn resolve_url(base: &str, href: &str) -> String {
    match Url::parse(base).and_then(|base| base.join(href)) {
        Ok(url) => url.to_string(),
        Err(_) => Url::parse(href)
            .map(|url| url.to_string())
            .unwrap_or_else(|_| href.to_string()),
    }
}

fn location_realm<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    args: &v8::FunctionCallbackArguments<'s>,
) -> Result<RealmId, Throw> {
    let id = host::this_obj(scope, args)?;
    Ok(crate::impls::window::singleton_realm(id))
}

fn realm_url(realm: RealmId) -> Url {
    let text = with(|host| host.realms[realm as usize].url.clone());
    Url::parse(&text).unwrap_or_else(|_| Url::parse("about:blank").unwrap())
}

pub fn host_of(url: &Url) -> String {
    match (url.host_str(), url.port()) {
        (Some(host), Some(port)) => format!("{host}:{port}"),
        (Some(host), None) => host.to_string(),
        _ => String::new(),
    }
}

pub fn url_part(url: &Url, part: &str) -> String {
    match part {
        "href" => url.to_string(),
        "origin" => {
            if url.scheme() == "about" || url.scheme() == "data" {
                "null".into()
            } else if url.scheme() == "blob" {
                Url::parse(url.path())
                    .map(|inner| inner.origin().ascii_serialization())
                    .unwrap_or_else(|_| "null".into())
            } else {
                url.origin().ascii_serialization()
            }
        }
        "protocol" => format!("{}:", url.scheme()),
        "host" => host_of(url),
        "hostname" => url.host_str().unwrap_or("").to_string(),
        "port" => url.port().map(|port| port.to_string()).unwrap_or_default(),
        "pathname" => url.path().to_string(),
        "search" => url
            .query()
            .filter(|query| !query.is_empty())
            .map(|query| format!("?{query}"))
            .unwrap_or_default(),
        "hash" => url
            .fragment()
            .filter(|fragment| !fragment.is_empty())
            .map(|fragment| format!("#{fragment}"))
            .unwrap_or_default(),
        "username" => url.username().to_string(),
        "password" => url.password().unwrap_or("").to_string(),
        _ => String::new(),
    }
}

macro_rules! location_part {
  ($name:ident, $part:expr) => {
    h!($name(scope, args, rv) {
      let realm = location_realm(scope, args)?;
      let url = realm_url(realm);
      let value = if $part == "origin" { with(|host| host.realms[realm as usize].origin.clone()) } else { url_part(&url, $part) };
      set_str(scope, rv, &value)
    });
  };
}

location_part!(location_href, "href");
location_part!(location_origin, "origin");
location_part!(location_protocol, "protocol");
location_part!(location_host, "host");
location_part!(location_hostname, "hostname");
location_part!(location_port, "port");
location_part!(location_pathname, "pathname");
location_part!(location_search, "search");
location_part!(location_hash, "hash");

pub fn request_navigation(realm: RealmId, url: &str) {
    host::log(format!("navigation requested realm {realm} {url}"));
    with(|host| {
        host.misc
            .insert("navigation", Box::new((realm, url.to_string())))
    });
    crate::impls::interact::navigate_page(realm, url);
}

h!(location_assign(scope, args, rv) {
  let realm = location_realm(scope, args)?;
  let href = arg_string(scope, args, 0)?;
  let url = resolve_url(realm_url(realm).as_ref(), &href);
  request_navigation(realm, &url);
  Ok(())
});

h!(location_reload(scope, args, rv) {
  let realm = location_realm(scope, args)?;
  let url = realm_url(realm).to_string();
  request_navigation(realm, &url);
  Ok(())
});

h!(location_set_hash(scope, args, rv) {
  let realm = location_realm(scope, args)?;
  let hash = arg_string(scope, args, 0)?;
  let mut url = realm_url(realm);
  url.set_fragment(Some(hash.trim_start_matches('#')));
  set_realm_url(realm, url.as_str());
  Ok(())
});

h!(location_ancestor_origins(scope, args, rv) {
  let realm = location_realm(scope, args)?;
  let mut origins = Vec::new();
  let mut current = with(|host| host.realms[realm as usize].parent);
  while let Some(parent) = current {
    origins.push(with(|host| host.realms[parent as usize].origin.clone()));
    current = with(|host| host.realms[parent as usize].parent);
  }
  let list = crate::impls::misc::string_list(scope, origins);
  rv.set(list.into());
  Ok(())
});

pub fn set_realm_url(realm: RealmId, url: &str) {
    let doc = with(|host| {
        host.realms[realm as usize].url = url.to_string();
        host.realms[realm as usize].doc
    });
    dom_mut(|dom| dom.doc_data_mut(doc).url = url.to_string());
}

h!(document_location(scope, args, rv) {
  let node = host::this_node(scope, args)?;
  let realm = crate::impls::scripts::realm_of_node(node);
  match realm {
    Some(realm) if with(|host| host.realms[realm as usize].doc) == node => {
      let object = crate::impls::window::singleton(scope, realm, "location", "Location", || Backing::Plain);
      rv.set(object.into());
    }
    _ => rv.set_null(),
  }
  Ok(())
});

h!(history_length(scope, args, rv) {
  rv.set_uint32(1);
  Ok(())
});

h!(history_state(scope, args, rv) {
  let id = host::this_obj(scope, args)?;
  let realm = crate::impls::window::singleton_realm(id);
  let state = with(|host| host.misc.get("history-state").and_then(|value| value.downcast_ref::<Vec<(RealmId, v8::Global<v8::Value>)>>()).and_then(|states| states.iter().find(|(owner, _)| *owner == realm).map(|(_, value)| v8::Global::clone(value))));
  match state {
    Some(state) => rv.set(v8::Local::new(scope, &state)),
    None => rv.set_null(),
  }
  Ok(())
});

h!(history_scroll_restoration(scope, args, rv) {
  set_str(scope, rv, "auto")
});

h!(history_replace_state(scope, args, rv) {
  let id = host::this_obj(scope, args)?;
  let realm = crate::impls::window::singleton_realm(id);
  need(args, 2, "replaceState", "History")?;
  let state = crate::impls::frames::clone_value(scope, args.get(0), realm)?;
  let state = v8::Global::new(scope, state);
  with(|host| {
    let entry = host.misc.entry("history-state").or_insert_with(|| Box::new(Vec::<(RealmId, v8::Global<v8::Value>)>::new()));
    if let Some(states) = entry.downcast_mut::<Vec<(RealmId, v8::Global<v8::Value>)>>() {
      states.retain(|(owner, _)| *owner != realm);
      states.push((realm, state));
    }
  });
  if args.length() > 2 && !args.get(2).is_null_or_undefined() {
    let href = arg_string(scope, args, 2)?;
    let current = realm_url(realm);
    let url = resolve_url(current.as_str(), &href);
    let next = Url::parse(&url).map_err(|_| Throw::Dom("SecurityError", format!("Failed to execute 'replaceState' on 'History': A history state object with URL '{url}' cannot be created in a document with origin '{}' and URL '{}'.", url_part(&current, "origin"), current)))?;
    if next.origin() != current.origin() {
      return Err(Throw::Dom("SecurityError", format!("Failed to execute 'replaceState' on 'History': A history state object with URL '{url}' cannot be created in a document with origin '{}' and URL '{}'.", url_part(&current, "origin"), current)));
    }
    set_realm_url(realm, &url);
  }
  Ok(())
});

pub struct UrlData {
    pub url: Url,
}

fn this_url<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    args: &v8::FunctionCallbackArguments<'s>,
) -> Result<Url, Throw> {
    host::this_data::<UrlData, _>(scope, args, |data| data.url.clone())
}

h!(url_constructor(scope, args, rv) {
  need(args, 1, "", "URL").map_err(|_| Throw::Type("Failed to construct 'URL': 1 argument required, but only 0 present.".into()))?;
  let input = arg_string(scope, args, 0)?;
  let parsed = if args.length() > 1 && !args.get(1).is_undefined() {
    let base = arg_string(scope, args, 1)?;
    Url::parse(&base).and_then(|base| base.join(&input)).map_err(|_| Throw::Type("Failed to construct 'URL': Invalid base URL".to_string()))?
  } else {
    Url::parse(&input).map_err(|_| Throw::Type("Failed to construct 'URL': Invalid URL".to_string()))?
  };
  host::adopt_this(scope, args.this(), Backing::Data(Box::new(UrlData { url: parsed })));
  Ok(())
});

macro_rules! url_part_getter {
  ($name:ident, $part:expr) => {
    h!($name(scope, args, rv) {
      let url = this_url(scope, args)?;
      set_str(scope, rv, &url_part(&url, $part))
    });
  };
}

url_part_getter!(url_href, "href");
url_part_getter!(url_origin, "origin");
url_part_getter!(url_protocol, "protocol");
url_part_getter!(url_host, "host");
url_part_getter!(url_hostname, "hostname");
url_part_getter!(url_port, "port");
url_part_getter!(url_pathname, "pathname");
url_part_getter!(url_search, "search");
url_part_getter!(url_hash, "hash");
url_part_getter!(url_username, "username");
url_part_getter!(url_password, "password");

h!(url_set_href(scope, args, rv) {
  let text = arg_string(scope, args, 0)?;
  let url = Url::parse(&text).map_err(|_| Throw::Type("Failed to set the 'href' property on 'URL': Invalid URL".to_string()))?;
  host::this_data::<UrlData, _>(scope, args, |data| data.url = url)?;
  Ok(())
});

macro_rules! url_setter {
  ($name:ident, |$url:ident, $value:ident| $body:expr) => {
    h!($name(scope, args, rv) {
      let $value = arg_string(scope, args, 0)?;
      host::this_data::<UrlData, _>(scope, args, |data| {
        let $url = &mut data.url;
        let _ = $body;
      })?;
      Ok(())
    });
  };
}

url_setter!(url_set_search, |url, value| url.set_query(
    if value.is_empty() {
        None
    } else {
        Some(value.trim_start_matches('?'))
    }
));
url_setter!(url_set_hash, |url, value| url.set_fragment(
    if value.is_empty() {
        None
    } else {
        Some(value.trim_start_matches('#'))
    }
));
url_setter!(url_set_pathname, |url, value| url.set_path(&value));
url_setter!(url_set_protocol, |url, value| url
    .set_scheme(value.trim_end_matches(':')));
url_setter!(url_set_hostname, |url, value| url.set_host(Some(&value)));

h!(url_search_params(scope, args, rv) {
  let url = this_url(scope, args)?;
  let query = url.query().unwrap_or("").to_string();
  let realm = host::realm_of_context(scope);
  let pairs: Vec<(String, String)> = url::form_urlencoded::parse(query.as_bytes()).into_owned().collect();
  let object = host::wrap_new(scope, Backing::Data(Box::new(crate::impls::misc::SearchParams { pairs })), realm, "URLSearchParams");
  rv.set(object.into());
  Ok(())
});

h!(url_can_parse(scope, args, rv) {
  let input = arg_string(scope, args, 0)?;
  let ok = if args.length() > 1 && !args.get(1).is_undefined() {
    let base = arg_string(scope, args, 1)?;
    Url::parse(&base).and_then(|base| base.join(&input)).is_ok()
  } else {
    Url::parse(&input).is_ok()
  };
  rv.set_bool(ok);
  Ok(())
});

h!(url_create_object_url(scope, args, rv) {
  let realm = host::realm_of_context(scope);
  let url = crate::impls::misc::register_blob_url(scope, realm, args.get(0))?;
  set_str(scope, rv, &url)
});

h!(url_revoke_object_url(scope, args, rv) {
  let url = arg_string(scope, args, 0)?;
  crate::impls::misc::revoke_blob_url(&url);
  Ok(())
});

pub fn entries() -> Vec<Entry> {
    use Kind::*;
    vec![
        ("Location", "href", Get, location_href),
        ("Location", "href", Set, location_assign),
        ("Location", "toString", Method, location_href),
        ("Location", "valueOf", Method, location_href),
        ("Location", "origin", Get, location_origin),
        ("Location", "protocol", Get, location_protocol),
        ("Location", "host", Get, location_host),
        ("Location", "hostname", Get, location_hostname),
        ("Location", "port", Get, location_port),
        ("Location", "pathname", Get, location_pathname),
        ("Location", "search", Get, location_search),
        ("Location", "hash", Get, location_hash),
        ("Location", "hash", Set, location_set_hash),
        ("Location", "assign", Method, location_assign),
        ("Location", "replace", Method, location_assign),
        ("Location", "reload", Method, location_reload),
        (
            "Location",
            "ancestorOrigins",
            Get,
            location_ancestor_origins,
        ),
        ("Document", "location", Get, document_location),
        ("Window", "location", Set, location_assign_window),
        ("History", "length", Get, history_length),
        ("History", "state", Get, history_state),
        (
            "History",
            "scrollRestoration",
            Get,
            history_scroll_restoration,
        ),
        ("History", "replaceState", Method, history_replace_state),
        ("History", "pushState", Method, history_replace_state),
        ("URL", "constructor", Construct, url_constructor),
        ("URL", "href", Get, url_href),
        ("URL", "href", Set, url_set_href),
        ("URL", "toString", Method, url_href),
        ("URL", "toJSON", Method, url_href),
        ("URL", "origin", Get, url_origin),
        ("URL", "protocol", Get, url_protocol),
        ("URL", "protocol", Set, url_set_protocol),
        ("URL", "host", Get, url_host),
        ("URL", "hostname", Get, url_hostname),
        ("URL", "hostname", Set, url_set_hostname),
        ("URL", "port", Get, url_port),
        ("URL", "pathname", Get, url_pathname),
        ("URL", "pathname", Set, url_set_pathname),
        ("URL", "search", Get, url_search),
        ("URL", "search", Set, url_set_search),
        ("URL", "hash", Get, url_hash),
        ("URL", "hash", Set, url_set_hash),
        ("URL", "username", Get, url_username),
        ("URL", "password", Get, url_password),
        ("URL", "searchParams", Get, url_search_params),
        ("URL", "canParse", StaticMethod, url_can_parse),
        (
            "URL",
            "createObjectURL",
            StaticMethod,
            url_create_object_url,
        ),
        (
            "URL",
            "revokeObjectURL",
            StaticMethod,
            url_revoke_object_url,
        ),
    ]
}

h!(location_assign_window(scope, args, rv) {
  let realm = crate::impls::window::this_realm(scope, args);
  let href = arg_string(scope, args, 0)?;
  let url = resolve_url(realm_url(realm).as_ref(), &href);
  request_navigation(realm, &url);
  Ok(())
});
