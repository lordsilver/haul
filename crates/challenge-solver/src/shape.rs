use serde::Deserialize;
use std::collections::HashMap;
use std::sync::OnceLock;

#[allow(dead_code)]
#[derive(Deserialize, Debug, Clone)]
pub struct FnInfo {
    pub n: String,
    pub l: i32,
    #[serde(default)]
    pub x: u8,
}

#[allow(dead_code)]
#[derive(Deserialize, Debug, Clone)]
#[serde(tag = "t")]
pub enum Info {
    #[serde(rename = "a")]
    Accessor {
        g: Option<FnInfo>,
        s: Option<FnInfo>,
    },
    #[serde(rename = "f")]
    Func(FnInfo),
    #[serde(rename = "n")]
    Num { v: serde_json::Value },
    #[serde(rename = "s")]
    Str { v: String },
    #[serde(rename = "b")]
    Bool { v: bool },
    #[serde(rename = "u")]
    Undef,
    #[serde(rename = "null")]
    Null,
    #[serde(rename = "o")]
    Obj { c: String },
    #[serde(rename = "y")]
    Sym { v: String },
    #[serde(rename = "i")]
    Big { v: String },
    #[serde(rename = "e")]
    Thrown { v: String },
}

#[derive(Deserialize, Debug, Clone)]
pub struct Prop(pub String, pub String, pub Info);

impl Prop {
    pub fn name(&self) -> &str {
        &self.0
    }
    pub fn enumerable(&self) -> bool {
        self.1.contains('e')
    }
    pub fn configurable(&self) -> bool {
        self.1.contains('c')
    }
    pub fn writable(&self) -> bool {
        self.1.contains('w')
    }
}

#[allow(dead_code)]
#[derive(Deserialize, Debug)]
pub struct Interface {
    pub l: i32,
    #[serde(rename = "protoParent")]
    pub proto_parent: Option<String>,
    pub statics: Vec<Prop>,
    pub proto: Vec<Prop>,
    pub construct: Option<String>,
    pub call: Option<String>,
}

#[allow(dead_code)]
#[derive(Deserialize, Debug)]
pub struct Instance {
    #[serde(default)]
    pub tag: Option<String>,
    #[serde(default)]
    pub chain: Vec<Option<String>>,
    #[serde(default)]
    pub props: Vec<Prop>,
    #[serde(default)]
    pub values: Vec<Prop>,
}

#[derive(Deserialize, Debug)]
pub struct Namespace {
    pub tag: String,
    pub props: Vec<Prop>,
}

#[derive(Deserialize, Debug)]
pub struct Shape {
    pub global: Vec<Prop>,
    pub interfaces: HashMap<String, Interface>,
    pub namespaces: HashMap<String, Namespace>,
    pub instances: HashMap<String, Instance>,
}

static WORKER_SHAPE: OnceLock<Shape> = OnceLock::new();

pub fn worker_shape() -> &'static Shape {
    WORKER_SHAPE.get_or_init(|| {
        serde_json::from_str(include_str!("../data/chrome-shape-worker.json"))
            .expect("chrome-shape-worker.json parses")
    })
}

pub fn shape() -> &'static Shape {
    crate::machine::memo(crate::machine::Slot::Shape, || {
        let mut shape: Shape = serde_json::from_str(include_str!("../data/chrome-shape.json"))
            .expect("chrome-shape.json parses");
        if let Some(machine) = crate::machine::realm_shape() {
            let recorded: serde_json::Value =
                serde_json::from_str(include_str!("../data/realm-shape.json"))
                    .expect("realm-shape.json parses");
            apply_machine(&mut shape, &recorded, machine);
        }
        shape
    })
}

const EVENT_TARGET_INTERFACES: [&str; 3] = [
    "Bluetooth",
    "BluetoothDevice",
    "BluetoothRemoteGATTCharacteristic",
];

fn entries(section: &serde_json::Value) -> Vec<(String, String, serde_json::Value)> {
    section
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|entry| {
            Some((
                entry.get(0)?.as_str()?.to_string(),
                entry
                    .get(1)
                    .and_then(|kind| kind.as_str())
                    .unwrap_or("")
                    .to_string(),
                entry.get(2).cloned().unwrap_or(serde_json::Value::Null),
            ))
        })
        .collect()
}

fn function(name: &str, length: i32) -> Info {
    Info::Func(FnInfo {
        n: name.to_string(),
        l: length,
        x: 1,
    })
}

fn member(name: &str, kind: &str) -> Prop {
    match kind {
        "N" | "F" => Prop(name.into(), "ecw".into(), function(name, 0)),
        "x" => Prop(
            name.into(),
            "ec".into(),
            Info::Accessor {
                g: Some(FnInfo {
                    n: format!("get {name}"),
                    l: 0,
                    x: 1,
                }),
                s: Some(FnInfo {
                    n: format!("set {name}"),
                    l: 1,
                    x: 1,
                }),
            },
        ),
        _ => Prop(
            name.into(),
            "ec".into(),
            Info::Accessor {
                g: Some(FnInfo {
                    n: format!("get {name}"),
                    l: 0,
                    x: 1,
                }),
                s: None,
            },
        ),
    }
}

fn placeholder(name: &str) -> Interface {
    Interface {
        l: 0,
        proto_parent: Some(
            if EVENT_TARGET_INTERFACES.contains(&name) {
                "EventTarget"
            } else {
                "Object"
            }
            .into(),
        ),
        statics: vec![
            Prop("length".into(), "c".into(), Info::Num { v: 0.into() }),
            Prop("name".into(), "c".into(), Info::Str { v: name.into() }),
            Prop(
                "prototype".into(),
                "".into(),
                Info::Obj {
                    c: format!("[object {name}]"),
                },
            ),
        ],
        proto: vec![
            Prop("constructor".into(), "cw".into(), function(name, 0)),
            Prop(
                "@@toStringTag".into(),
                "c".into(),
                Info::Str { v: name.into() },
            ),
        ],
        construct: Some(format!(
            "TypeError: Failed to construct '{name}': Illegal constructor"
        )),
        call: Some("TypeError: Illegal constructor".into()),
    }
}

fn insert_ordered(list: &mut Vec<Prop>, prop: Prop, order: &[String]) {
    let position = order.iter().position(|name| *name == prop.0).unwrap_or(0);
    let after = order[..position]
        .iter()
        .rev()
        .find_map(|name| list.iter().position(|existing| existing.0 == *name));
    list.insert(after.map(|index| index + 1).unwrap_or(list.len()), prop);
}

fn apply_machine(shape: &mut Shape, recorded: &serde_json::Value, machine: &serde_json::Value) {
    for section in ["hidden", "enumerable"] {
        let before = entries(&recorded["window"][section]);
        let after = entries(&machine["window"][section]);
        let order: Vec<String> = after.iter().map(|entry| entry.0.clone()).collect();
        for (name, _, _) in before.iter().filter(|entry| !order.contains(&entry.0)) {
            shape.global.retain(|prop| prop.0 != *name);
            if section == "hidden" {
                shape.interfaces.remove(name);
            }
        }
        for (name, kind, _) in after
            .iter()
            .filter(|entry| !before.iter().any(|old| old.0 == entry.0))
        {
            if section == "hidden" && kind == "N" {
                insert_ordered(
                    &mut shape.global,
                    Prop(name.clone(), "cw".into(), function(name, 0)),
                    &order,
                );
                shape
                    .interfaces
                    .entry(name.clone())
                    .or_insert_with(|| placeholder(name));
            }
        }
    }
    for (section, iface, instance) in [
        ("navigator", "Navigator", Some("navigator")),
        ("document", "Document", None),
        ("screen", "Screen", Some("screen")),
    ] {
        let before = entries(&recorded[section]);
        let after = entries(&machine[section]);
        let order: Vec<String> = after.iter().map(|entry| entry.0.clone()).collect();
        let Some(interface) = shape.interfaces.get_mut(iface) else {
            continue;
        };
        for (name, _, _) in before.iter().filter(|entry| !order.contains(&entry.0)) {
            interface.proto.retain(|prop| prop.0 != *name);
        }
        for (name, kind, _) in after
            .iter()
            .filter(|entry| !before.iter().any(|old| old.0 == entry.0))
        {
            if !interface.proto.iter().any(|prop| prop.0 == *name) {
                insert_ordered(&mut interface.proto, member(name, kind), &order);
            }
        }
        let Some(instance) = instance.and_then(|key| shape.instances.get_mut(key)) else {
            continue;
        };
        instance
            .values
            .retain(|value| value.0 != iface || order.contains(&value.1));
        for (name, _, value) in after.iter().filter(|entry| entry.1 == "v") {
            if let Some(existing) = instance
                .values
                .iter_mut()
                .find(|existing| existing.0 == iface && existing.1 == *name)
            {
                existing.2 = match value {
                    serde_json::Value::String(text) => Info::Str { v: text.clone() },
                    serde_json::Value::Bool(flag) => Info::Bool { v: *flag },
                    serde_json::Value::Null => Info::Null,
                    other => Info::Num { v: other.clone() },
                };
            }
        }
    }
}
