//! The subset of Figma's REST shapes kit reads. Unknown fields are skipped while
//! parsing, so a big file costs memory only for what kit uses. Numbers and strings
//! are read leniently: a value of another type counts as absent instead of failing
//! the whole file.

use indexmap::IndexMap;
use serde::{Deserialize, Deserializer};
use serde_json::Value;

fn num<'de, D: Deserializer<'de>>(d: D) -> Result<Option<f64>, D::Error> {
    Ok(Value::deserialize(d)?.as_f64())
}

fn text<'de, D: Deserializer<'de>>(d: D) -> Result<Option<String>, D::Error> {
    Ok(match Value::deserialize(d)? {
        Value::String(s) => Some(s),
        _ => None,
    })
}

fn flag<'de, D: Deserializer<'de>>(d: D) -> Result<Option<bool>, D::Error> {
    Ok(Value::deserialize(d)?.as_bool())
}

/// An object of type `T`; anything else (or an object that does not fit) reads as absent.
fn object<'de, D: Deserializer<'de>, T: serde::de::DeserializeOwned>(
    d: D,
) -> Result<Option<T>, D::Error> {
    Ok(serde_json::from_value(Value::deserialize(d)?).ok())
}

/// A list of `T`; anything else reads as absent, and an entry that does not fit is skipped.
fn list<'de, D: Deserializer<'de>, T: serde::de::DeserializeOwned>(
    d: D,
) -> Result<Option<Vec<T>>, D::Error> {
    Ok(match Value::deserialize(d)? {
        Value::Array(items) => Some(
            items
                .into_iter()
                .filter_map(|v| serde_json::from_value(v).ok())
                .collect(),
        ),
        _ => None,
    })
}

/// Child nodes, read straight from the text (no `Value` copy of a whole subtree);
/// anything but a list reads as absent.
fn children<'de, D: Deserializer<'de>>(d: D) -> Result<Option<Vec<Node>>, D::Error> {
    struct Kids;

    impl<'de> serde::de::Visitor<'de> for Kids {
        type Value = Option<Vec<Node>>;

        fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
            f.write_str("a list of nodes")
        }

        fn visit_seq<A: serde::de::SeqAccess<'de>>(
            self,
            mut seq: A,
        ) -> Result<Self::Value, A::Error> {
            let mut out = Vec::new();
            while let Some(node) = seq.next_element::<Node>()? {
                out.push(node);
            }
            Ok(Some(out))
        }

        fn visit_map<A: serde::de::MapAccess<'de>>(
            self,
            mut map: A,
        ) -> Result<Self::Value, A::Error> {
            while map
                .next_entry::<serde::de::IgnoredAny, serde::de::IgnoredAny>()?
                .is_some()
            {}
            Ok(None)
        }

        fn visit_bool<E>(self, _: bool) -> Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_i64<E>(self, _: i64) -> Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_u64<E>(self, _: u64) -> Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_f64<E>(self, _: f64) -> Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_str<E>(self, _: &str) -> Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_unit<E>(self) -> Result<Self::Value, E> {
            Ok(None)
        }
    }

    d.deserialize_any(Kids)
}

/// A string where Figma promises one; anything else reads as empty.
fn string<'de, D: Deserializer<'de>>(d: D) -> Result<String, D::Error> {
    Ok(text(d)?.unwrap_or_default())
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct Color {
    #[serde(default, deserialize_with = "num")]
    pub r: Option<f64>,
    #[serde(default, deserialize_with = "num")]
    pub g: Option<f64>,
    #[serde(default, deserialize_with = "num")]
    pub b: Option<f64>,
    #[serde(default, deserialize_with = "num")]
    pub a: Option<f64>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct Paint {
    #[serde(rename = "type", default, deserialize_with = "string")]
    pub kind: String,
    #[serde(default, deserialize_with = "flag")]
    pub visible: Option<bool>,
    #[serde(default, deserialize_with = "num")]
    pub opacity: Option<f64>,
    #[serde(default, deserialize_with = "object")]
    pub color: Option<Color>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct Rect {
    #[serde(default, deserialize_with = "num")]
    pub x: Option<f64>,
    #[serde(default, deserialize_with = "num")]
    pub y: Option<f64>,
    #[serde(default, deserialize_with = "num")]
    pub width: Option<f64>,
    #[serde(default, deserialize_with = "num")]
    pub height: Option<f64>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TypeStyle {
    #[serde(default, deserialize_with = "text")]
    pub font_family: Option<String>,
    #[serde(default, deserialize_with = "num")]
    pub font_weight: Option<f64>,
    #[serde(default, deserialize_with = "num")]
    pub font_size: Option<f64>,
    #[serde(default, deserialize_with = "num")]
    pub line_height_px: Option<f64>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct Effect {
    #[serde(rename = "type", default, deserialize_with = "string")]
    pub kind: String,
    #[serde(default, deserialize_with = "flag")]
    pub visible: Option<bool>,
    #[serde(default, deserialize_with = "num")]
    pub radius: Option<f64>,
}

/// A node as Figma sends it, children nested. `FigmaFile` moves the children into
/// its own index, so a stored node keeps `children` empty.
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Node {
    #[serde(default, deserialize_with = "string")]
    pub id: String,
    #[serde(default, deserialize_with = "string")]
    pub name: String,
    #[serde(rename = "type", default, deserialize_with = "string")]
    pub kind: String,
    #[serde(default, deserialize_with = "children")]
    pub children: Option<Vec<Node>>,
    #[serde(default, deserialize_with = "flag")]
    pub visible: Option<bool>,
    #[serde(default, deserialize_with = "text")]
    pub characters: Option<String>,
    #[serde(default, deserialize_with = "object")]
    pub absolute_bounding_box: Option<Rect>,
    #[serde(default, deserialize_with = "list")]
    pub fills: Option<Vec<Paint>>,
    #[serde(default, deserialize_with = "list")]
    pub strokes: Option<Vec<Paint>>,
    #[serde(default, deserialize_with = "num")]
    pub stroke_weight: Option<f64>,
    #[serde(default, deserialize_with = "num")]
    pub corner_radius: Option<f64>,
    #[serde(default, deserialize_with = "num")]
    pub opacity: Option<f64>,
    #[serde(default, deserialize_with = "object")]
    pub style: Option<TypeStyle>,
    /// Style ids by role (`fill`, `text`, `effect`, `stroke`, `grid`).
    #[serde(default, deserialize_with = "styles")]
    pub styles: Option<Vec<(String, String)>>,
    #[serde(default, deserialize_with = "list")]
    pub effects: Option<Vec<Effect>>,
    #[serde(default, deserialize_with = "text")]
    pub layout_mode: Option<String>,
    #[serde(default, deserialize_with = "num")]
    pub item_spacing: Option<f64>,
    #[serde(default, deserialize_with = "num")]
    pub padding_left: Option<f64>,
    #[serde(default, deserialize_with = "num")]
    pub padding_right: Option<f64>,
    #[serde(default, deserialize_with = "num")]
    pub padding_top: Option<f64>,
    #[serde(default, deserialize_with = "num")]
    pub padding_bottom: Option<f64>,
    #[serde(default, deserialize_with = "text")]
    pub primary_axis_align_items: Option<String>,
    #[serde(default, deserialize_with = "text")]
    pub counter_axis_align_items: Option<String>,
    #[serde(default, deserialize_with = "text")]
    pub layout_sizing_horizontal: Option<String>,
    #[serde(default, deserialize_with = "text")]
    pub layout_sizing_vertical: Option<String>,
    #[serde(default, deserialize_with = "text")]
    pub component_id: Option<String>,
}

fn styles<'de, D: Deserializer<'de>>(d: D) -> Result<Option<Vec<(String, String)>>, D::Error> {
    Ok(match Value::deserialize(d)? {
        Value::Object(map) => Some(
            map.into_iter()
                .filter_map(|(k, v)| match v {
                    Value::String(s) => Some((k, s)),
                    _ => None,
                })
                .collect(),
        ),
        _ => None,
    })
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StyleMeta {
    #[serde(default, deserialize_with = "string")]
    pub name: String,
    #[serde(default, deserialize_with = "string")]
    pub style_type: String,
    #[serde(default, deserialize_with = "text")]
    pub description: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ComponentMeta {
    #[serde(default, deserialize_with = "string")]
    pub key: String,
    #[serde(default, deserialize_with = "string")]
    pub name: String,
    #[serde(default, deserialize_with = "text")]
    pub component_set_id: Option<String>,
}

/// `GET /v1/files/:key`
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FileResponse {
    #[serde(default, deserialize_with = "string")]
    pub name: String,
    #[serde(default, deserialize_with = "string")]
    pub last_modified: String,
    #[serde(default, deserialize_with = "string")]
    pub version: String,
    #[serde(default)]
    pub document: Node,
    #[serde(default)]
    pub styles: Option<IndexMap<String, StyleMeta>>,
    #[serde(default)]
    pub components: Option<IndexMap<String, ComponentMeta>>,
    #[serde(default)]
    pub component_sets: Option<IndexMap<String, ComponentMeta>>,
}

/// `GET /v1/files/:key/nodes?ids=…&depth=0`: a node is `null` when the file has none with that id.
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NodesResponse {
    #[serde(default, deserialize_with = "string")]
    pub name: String,
    #[serde(default, deserialize_with = "string")]
    pub last_modified: String,
    #[serde(default, deserialize_with = "string")]
    pub version: String,
    #[serde(default)]
    pub nodes: IndexMap<String, Option<NodeEntry>>,
}

#[derive(Debug, Default, Deserialize)]
pub struct NodeEntry {
    #[serde(default)]
    pub document: Node,
}

/// `GET /v1/files/:key/meta`
#[derive(Debug, Default, Deserialize)]
pub struct MetaResponse {
    #[serde(default)]
    pub file: MetaFile,
}

#[derive(Debug, Default, Deserialize)]
pub struct MetaFile {
    #[serde(default, deserialize_with = "text")]
    pub name: Option<String>,
    /// `figma`, `figjam`, `slides` and others.
    #[serde(rename = "editorType", default, deserialize_with = "text")]
    pub editor_type: Option<String>,
    #[serde(default, deserialize_with = "text")]
    pub version: Option<String>,
    #[serde(default, deserialize_with = "text")]
    pub last_touched_at: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct CommentResponse {
    #[serde(default)]
    pub comments: Vec<Comment>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct Comment {
    #[serde(default, deserialize_with = "string")]
    pub id: String,
    #[serde(default, deserialize_with = "string")]
    pub message: String,
    #[serde(default, deserialize_with = "string")]
    pub created_at: String,
    #[serde(default, deserialize_with = "text")]
    pub resolved_at: Option<String>,
    #[serde(default, deserialize_with = "text")]
    pub parent_id: Option<String>,
    #[serde(default)]
    pub user: Option<User>,
    #[serde(default)]
    pub client_meta: Option<ClientMeta>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct User {
    #[serde(default, deserialize_with = "text")]
    pub handle: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct ClientMeta {
    #[serde(default, deserialize_with = "text")]
    pub node_id: Option<String>,
}
