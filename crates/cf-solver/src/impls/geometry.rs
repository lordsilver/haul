use super::util::*;
use crate::bindings::{Kind, v8_str};
use crate::h;
use crate::host::{self, Backing};
use crate::impls::Entry;

#[derive(Clone, Copy)]
pub struct Rect {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

pub struct RectList(pub Vec<v8::Global<v8::Object>>);

pub fn dom_rect<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    x: f64,
    y: f64,
    width: f64,
    height: f64,
) -> v8::Local<'s, v8::Object> {
    let realm = host::realm_of_context(scope);
    host::wrap_new(
        scope,
        Backing::Data(Box::new(Rect {
            x,
            y,
            width,
            height,
        })),
        realm,
        "DOMRect",
    )
}

pub fn rect_list<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    rects: Vec<v8::Local<'s, v8::Object>>,
) -> v8::Local<'s, v8::Object> {
    let realm = host::realm_of_context(scope);
    let globals = rects
        .into_iter()
        .map(|rect| v8::Global::new(scope, rect))
        .collect();
    host::wrap_new(
        scope,
        Backing::Data(Box::new(RectList(globals))),
        realm,
        "DOMRectList",
    )
}

fn this_rect<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    args: &v8::FunctionCallbackArguments<'s>,
) -> Result<Rect, crate::bindings::Throw> {
    host::this_data::<Rect, _>(scope, args, |rect| *rect)
}

macro_rules! rect_getter {
  ($name:ident, |$r:ident| $value:expr) => {
    h!($name(scope, args, rv) {
      let $r = this_rect(scope, args)?;
      rv.set_double($value);
      Ok(())
    });
  };
}

rect_getter!(rect_x, |r| r.x);
rect_getter!(rect_y, |r| r.y);
rect_getter!(rect_width, |r| r.width);
rect_getter!(rect_height, |r| r.height);
rect_getter!(rect_top, |r| r.y.min(r.y + r.height));
rect_getter!(rect_left, |r| r.x.min(r.x + r.width));
rect_getter!(rect_right, |r| r.x.max(r.x + r.width));
rect_getter!(rect_bottom, |r| r.y.max(r.y + r.height));

macro_rules! rect_setter {
  ($name:ident, |$r:ident, $value:ident| $body:expr) => {
    h!($name(scope, args, rv) {
      let $value = arg_f64(scope, args, 0)?;
      host::this_data::<Rect, _>(scope, args, |$r| $body)?;
      Ok(())
    });
  };
}

rect_setter!(set_rect_x, |r, value| r.x = value);
rect_setter!(set_rect_y, |r, value| r.y = value);
rect_setter!(set_rect_width, |r, value| r.width = value);
rect_setter!(set_rect_height, |r, value| r.height = value);

h!(rect_to_json(scope, args, rv) {
  let rect = this_rect(scope, args)?;
  let object = v8::Object::new(scope);
  for (name, value) in [("x", rect.x), ("y", rect.y), ("width", rect.width), ("height", rect.height), ("top", rect.y.min(rect.y + rect.height)), ("right", rect.x.max(rect.x + rect.width)), ("bottom", rect.y.max(rect.y + rect.height)), ("left", rect.x.min(rect.x + rect.width))] {
    let number = v8::Number::new(scope, value).into();
    set_prop(scope, object, name, number);
  }
  rv.set(object.into());
  Ok(())
});

h!(rect_constructor(scope, args, rv) {
  let mut values = [0.0; 4];
  for (index, value) in values.iter_mut().enumerate() {
    if args.length() > index as i32 && !args.get(index as i32).is_undefined() {
      *value = arg_f64(scope, args, index as i32)?;
    }
  }
  host::adopt_this(scope, args.this(), Backing::Data(Box::new(Rect { x: values[0], y: values[1], width: values[2], height: values[3] })));
  Ok(())
});

h!(rect_list_length(scope, args, rv) {
  let length = host::this_data::<RectList, _>(scope, args, |list| list.0.len())?;
  rv.set_uint32(length as u32);
  Ok(())
});

h!(rect_list_item(scope, args, rv) {
  let index = arg_u32(scope, args, 0)? as usize;
  let item = host::this_data::<RectList, _>(scope, args, |list| list.0.get(index).cloned())?;
  match item {
    Some(item) => rv.set(v8::Local::new(scope, &item).into()),
    None => rv.set_null(),
  }
  Ok(())
});

pub fn entries() -> Vec<Entry> {
    use Kind::*;
    let _ = v8_str;
    vec![
        ("DOMRectReadOnly", "x", Get, rect_x),
        ("DOMRectReadOnly", "y", Get, rect_y),
        ("DOMRectReadOnly", "width", Get, rect_width),
        ("DOMRectReadOnly", "height", Get, rect_height),
        ("DOMRectReadOnly", "top", Get, rect_top),
        ("DOMRectReadOnly", "left", Get, rect_left),
        ("DOMRectReadOnly", "right", Get, rect_right),
        ("DOMRectReadOnly", "bottom", Get, rect_bottom),
        ("DOMRectReadOnly", "toJSON", Method, rect_to_json),
        (
            "DOMRectReadOnly",
            "constructor",
            Construct,
            rect_constructor,
        ),
        ("DOMRect", "x", Get, rect_x),
        ("DOMRect", "y", Get, rect_y),
        ("DOMRect", "width", Get, rect_width),
        ("DOMRect", "height", Get, rect_height),
        ("DOMRect", "x", Set, set_rect_x),
        ("DOMRect", "y", Set, set_rect_y),
        ("DOMRect", "width", Set, set_rect_width),
        ("DOMRect", "height", Set, set_rect_height),
        ("DOMRect", "constructor", Construct, rect_constructor),
        ("DOMRectList", "length", Get, rect_list_length),
        ("DOMRectList", "item", Method, rect_list_item),
    ]
}
