//! Read-only Card IR model (schema 0.1). Pure data: no HTML, CSS or JS.

use std::collections::BTreeMap;

use serde::{Deserialize, Deserializer};

pub type Style = BTreeMap<String, String>;

#[derive(Debug, Clone, Deserialize)]
pub struct Document {
    pub ir_version: String,
    pub card_id: String,
    #[serde(default)]
    pub notetype: String,
    #[serde(default)]
    pub layout_mode: String,
    #[serde(default)]
    pub assets: Vec<Asset>,
    #[serde(default)]
    pub variants: Vec<String>,
    pub sides: Sides,
    #[serde(default)]
    pub unsupported: Vec<String>,
    #[serde(default)]
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Asset {
    pub name: String,
    #[serde(default)]
    pub kind: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Sides {
    pub question: BTreeMap<String, Frame>,
    pub answer: BTreeMap<String, Frame>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Frame {
    pub width: f32,
    pub height: f32,
    pub root: Node,
    #[serde(default)]
    pub node_count: u32,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Rect {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Run {
    pub text: String,
    pub rect: Rect,
    #[serde(default, deserialize_with = "style_map")]
    pub style: Style,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Node {
    pub id: u32,
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(default, deserialize_with = "style_map")]
    pub style: Style,
    pub rect: Rect,
    #[serde(default)]
    pub tag: Option<String>,
    #[serde(default)]
    pub attrs: BTreeMap<String, String>,
    #[serde(default)]
    pub text: Option<String>,
    #[serde(default)]
    pub src: Option<String>,
    #[serde(default)]
    pub runs: Vec<Run>,
    #[serde(default)]
    pub children: Vec<Node>,
    #[serde(default)]
    pub actions: Vec<Action>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Action {
    #[serde(default)]
    pub on: String,
    pub kind: String,
    #[serde(default)]
    pub src: Option<String>,
    #[serde(default)]
    pub href: Option<String>,
    #[serde(default)]
    pub command: Option<String>,
    #[serde(default)]
    pub target: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Side {
    Question,
    Answer,
}

impl Document {
    pub fn from_path(path: &std::path::Path) -> Result<Self, String> {
        let bytes = std::fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
        serde_json::from_slice(&bytes).map_err(|e| format!("{}: {e}", path.display()))
    }

    pub fn side(&self, side: Side) -> &BTreeMap<String, Frame> {
        match side {
            Side::Question => &self.sides.question,
            Side::Answer => &self.sides.answer,
        }
    }

    /// Exact theme+width first, then the closest width of the same theme, and
    /// finally any variant (the schema guarantees at least one per side).
    pub fn select(&self, side: Side, dark: bool, width: f32) -> Option<Variant<'_>> {
        let frames = self.side(side);
        let theme = if dark { "dark" } else { "light" };
        let mut same_theme: Vec<(&String, &Frame, f32)> = frames
            .iter()
            .filter_map(|(key, frame)| {
                let (t, w) = parse_variant(key)?;
                (t == theme).then_some((key, frame, w))
            })
            .collect();
        same_theme.sort_by(|a, b| {
            (a.2 - width)
                .abs()
                .partial_cmp(&(b.2 - width).abs())
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        if let Some((key, frame, _)) = same_theme.first() {
            return Some(Variant { key, frame });
        }
        frames
            .iter()
            .next()
            .map(|(key, frame)| Variant { key, frame })
    }
}

pub struct Variant<'a> {
    pub key: &'a str,
    pub frame: &'a Frame,
}

fn parse_variant(key: &str) -> Option<(&str, f32)> {
    let (theme, rest) = key.split_once('@')?;
    let width = rest.split('x').next()?.parse::<f32>().ok()?;
    Some((theme, width))
}

/// The schema allows a style value to be a string or a number; the renderer
/// only ever wants the textual CSS value.
fn style_map<'de, D>(deserializer: D) -> Result<Style, D::Error>
where
    D: Deserializer<'de>,
{
    let raw = BTreeMap::<String, serde_json::Value>::deserialize(deserializer)?;
    Ok(raw
        .into_iter()
        .filter_map(|(key, value)| {
            let text = match value {
                serde_json::Value::String(text) => text,
                serde_json::Value::Number(number) => number.to_string(),
                serde_json::Value::Bool(flag) => flag.to_string(),
                _ => return None,
            };
            (!text.is_empty()).then_some((key, text))
        })
        .collect())
}
