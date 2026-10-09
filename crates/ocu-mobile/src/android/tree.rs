//! Android's view hierarchy as a [`UiNode`] tree: from `uiautomator dump`'s
//! XML, or from the shell helper's JSON (which also says how to find each
//! node again, for accessibility actions).

use anyhow::{bail, Context as _, Result};
use quick_xml::events::Event;
use serde_json::Value;

use ocu_core::{Rect, TreeOptions, UiNode};

use crate::elements::{Element, Elements};

#[derive(Clone, Debug, Default)]
pub struct RawNode {
    pub class: String,
    pub text: String,
    pub desc: String,
    pub hint: String,
    pub res: String,
    /// left, top, right, bottom in device pixels.
    pub bounds: [f64; 4],
    pub clickable: bool,
    pub long_clickable: bool,
    pub scrollable: bool,
    pub editable: bool,
    pub checkable: bool,
    pub checked: bool,
    pub enabled: bool,
    pub focused: bool,
    pub focusable: bool,
    pub selected: bool,
    pub password: bool,
    /// Shown to the user: on screen and not covered.
    pub visible: bool,
    /// The helper's path to the node: window index, then child indexes.
    pub path: Vec<usize>,
    pub children: Vec<RawNode>,
}

/// `uiautomator dump`'s XML. Its nodes carry no path; actions on them
/// fall back to touching their frame.
pub fn parse_uiautomator(xml: &str) -> Result<Vec<RawNode>> {
    let start = xml
        .find("<hierarchy")
        .context("uiautomator printed no hierarchy")?;
    let end = xml
        .rfind("</hierarchy>")
        .map(|i| i + "</hierarchy>".len())
        .unwrap_or(xml.len());
    let mut reader = quick_xml::Reader::from_str(&xml[start..end]);
    let mut stack: Vec<RawNode> = Vec::new();
    let mut roots = Vec::new();
    loop {
        match reader.read_event()? {
            Event::Start(e) if e.name().as_ref() == b"node" => stack.push(xml_node(&e)?),
            Event::Empty(e) if e.name().as_ref() == b"node" => {
                let n = xml_node(&e)?;
                match stack.last_mut() {
                    Some(parent) => parent.children.push(n),
                    None => roots.push(n),
                }
            }
            Event::End(e) if e.name().as_ref() == b"node" => {
                let n = stack.pop().context("unbalanced uiautomator XML")?;
                match stack.last_mut() {
                    Some(parent) => parent.children.push(n),
                    None => roots.push(n),
                }
            }
            Event::Eof => break,
            _ => {}
        }
    }
    Ok(roots)
}

fn xml_node(e: &quick_xml::events::BytesStart) -> Result<RawNode> {
    let mut n = RawNode {
        enabled: true,
        // uiautomator lists only what is on screen.
        visible: true,
        ..Default::default()
    };
    for attr in e.attributes() {
        let attr = attr?;
        let value = attr
            .normalized_value(quick_xml::XmlVersion::Implicit1_0)?
            .into_owned();
        let yes = value == "true";
        match attr.key.as_ref() {
            b"class" => n.class = value,
            b"text" => n.text = value,
            b"content-desc" => n.desc = value,
            b"hint" => n.hint = value,
            b"resource-id" => n.res = value,
            b"bounds" => n.bounds = parse_bounds(&value).unwrap_or_default(),
            b"clickable" => n.clickable = yes,
            b"long-clickable" => n.long_clickable = yes,
            b"scrollable" => n.scrollable = yes,
            b"checkable" => n.checkable = yes,
            b"checked" => n.checked = yes,
            b"enabled" => n.enabled = yes,
            b"focused" => n.focused = yes,
            b"focusable" => n.focusable = yes,
            b"selected" => n.selected = yes,
            b"password" => n.password = yes,
            _ => {}
        }
    }
    n.editable = n.class.ends_with("EditText") || n.class.ends_with("AutoCompleteTextView");
    Ok(n)
}

/// "[0,63][1080,210]" → [0, 63, 1080, 210].
fn parse_bounds(s: &str) -> Option<[f64; 4]> {
    let nums: Vec<f64> = s
        .split(|c: char| !c.is_ascii_digit() && c != '-')
        .filter(|p| !p.is_empty())
        .map(|p| p.parse().ok())
        .collect::<Option<_>>()?;
    match nums[..] {
        [l, t, r, b] => Some([l, t, r, b]),
