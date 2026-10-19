//! Extraction: typed values read from a window by Cloudflare's Clairic
//! extraction model. The window's accessibility tree is the state Clairic
//! reads and its screenshot an image beside it; each field asked for comes
//! back as a value of its type (text, number, date, list, estimate…) with a
//! confidence, or null when the window does not show it. Nothing is
//! generated. A text answer is a span of the tree, so it also names the
//! element whose line it came from, ready for click or set_value.

use std::time::Duration;

use anyhow::{anyhow, bail, Context as _, Result};
use serde_json::{json, Map, Value};

use ocu_core::{Handler, Request, Response, TreeOptions};

use crate::config::{Config, ExtractConfig, RecipeConfig};
use crate::tools::Output;

/// Clairic's field types.
pub const FIELD_TYPES: &[&str] = &[
    "text", "number", "date", "time", "datetime", "duration", "list", "estimate", "forecast",
];

/// Clairic takes at most four images.
const MAX_IMAGES: usize = 4;

/// Whether the tool is offered: turned on, with a Cloudflare account to call.
pub fn available() -> bool {
    let config = Config::load();
    config.extract.enabled && has_credentials(&config.recipe)
}

/// Fails, saying where to add them, without a Cloudflare account to call.
pub fn require_credentials(r: &RecipeConfig) -> Result<()> {
    if !has_credentials(r) {
        bail!("no Cloudflare account id or API token; add them in the OpenComputerUse settings (or set CLOUDFLARE_ACCOUNT_ID and CLOUDFLARE_API_TOKEN)");
    }
    Ok(())
}

fn has_credentials(r: &RecipeConfig) -> bool {
    !r.cloudflare_account_id.trim().is_empty() && !r.cloudflare_api_token.trim().is_empty()
}

pub fn tool_definition() -> Value {
    json!({
        "name": "extract",
        "description": "Read typed values from a session's window in one fast call, without reading the tree or screenshot yourself. Cloudflare's Clairic extraction model reads the window's accessibility tree together with its screenshot, and returns one value per field you define: its type (text, number, date, time, datetime, duration, list, estimate, forecast), a confidence, and p_null (the chance the window doesn't show it); null when it doesn't. Use it to pull values out of a busy window (a total, a date, every row's name, how many unread items) or to find an element: a text answer is a span of the tree, so it comes with `element`, the id of the line it came from (lists come with `elements`), ready for click, set_value and element_action. Values are well formed, not necessarily right: check low-confidence ones before acting on them.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "session_id": { "type": "string", "description": "The id start_session returned." },
                "window_id": { "type": "integer", "description": "A window id from list_windows. Defaults to the app's main window." },
                "fields": {
                    "type": "object",
                    "description": "Field name (letters, digits, _ . -) to its spec: {\"type\": ..., \"instructions\": what it should contain}. Numbers take `unit`, `integer` and `decimals`; durations a `unit` (seconds to years); lists `items` (text, number or date); estimates `min`, `max` and optionally `step` and `scale`; forecasts also `horizon` and `interval`; any field `null_threshold`. Example: {\"save_button\": {\"type\": \"text\", \"instructions\": \"The Save button's element id\"}, \"total\": {\"type\": \"number\", \"decimals\": 2, \"unit\": \"USD\"}, \"rows\": {\"type\": \"list\", \"items\": \"text\", \"instructions\": \"Each message subject\"}}.",
                    "additionalProperties": {
                        "type": "object",
                        "properties": {
                            "type": { "type": "string", "enum": FIELD_TYPES },
                            "instructions": { "type": "string" },
                        },
                        "required": ["type"],
                    },
                },
                "context": { "type": "string", "description": "More for the model to read beside the window, such as \"Today: 2026-10-19\" for fields that depend on the date." },
                "reference_date": { "type": "string", "description": "ISO date that anchors dates shown without a year." },
                "ui_tree": { "type": "boolean", "description": "Read the accessibility tree. Default true; without one, values are read from the screenshot alone." },
                "screenshot": { "type": "boolean", "description": "Send the window's screenshot with the tree. Defaults to the OpenComputerUse setting (on)." },
            },
            "required": ["session_id", "fields"],
        },
    })
}

/// What one Clairic call reads.
#[derive(Default)]
pub struct Input {
    pub state: String,
    /// PNG, JPEG or WebP bytes.
    pub images: Vec<Vec<u8>>,
    pub fields: Map<String, Value>,
    pub reference_date: Option<String>,
}

/// The `extract` tool: the window's tree and screenshot, then Clairic.
pub fn run(handler: &mut dyn Handler, args: &Value) -> Result<Output> {
    let config = Config::load();
    let session = args
        .get("session_id")
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow!("missing \"session_id\""))?
        .to_string();
    let window = args.get("window_id").and_then(Value::as_u64);
    let flag = |k: &str, d: bool| args.get(k).and_then(Value::as_bool).unwrap_or(d);
    let fields = fields_arg(args.get("fields"))?;

    let mut state = String::new();
    let mut elements = 0;
    if flag("ui_tree", true) {
        match handler.handle(Request::UiTree {
            session: session.clone(),
            window,
            options: TreeOptions::default(),
        }) {
            Ok(Response::UiTree(t)) => {
                let tree = t.render();
                if !tree.trim().is_empty() {
                    elements = tree.lines().count();
                    state = tree_state(&tree);
                }
            }
            Ok(_) => bail!("unexpected reply"),
            // Some windows have no tree; the screenshot may still do.
            Err(e) => log::info!("extract: no accessibility tree: {e:#}"),
        }
    }
    let mut images = Vec::new();
    let mut shot = Value::Bool(false);
    let mut notes = Vec::new();
    if flag("screenshot", config.extract.screenshots) || state.is_empty() {
        match handler.handle(Request::Screenshot { session, window }) {
            Ok(Response::Screenshot(s)) => {
                shot = json!(format!("{}x{}", s.width, s.height));
                images.push(s.png);
            }
            Ok(_) => bail!("unexpected reply"),
            // The tree alone still answers most fields.
            Err(e) if !state.is_empty() => {
                log::warn!("extract: no screenshot: {e:#}");
                notes.push(format!("Read from the tree alone: no screenshot ({e:#})."));
            }
            Err(e) => {
                return Err(e.context("the window has no accessibility tree, and no screenshot"))
            }
        }
    }
    if let Some(c) = args
        .get("context")
        .and_then(Value::as_str)
        .filter(|c| !c.trim().is_empty())
    {
        if !state.is_empty() {
            state.push('\n');
        }
        state.push_str(c);
    }
    let input = Input {
        state,
        images,
        fields,
        reference_date: args
            .get("reference_date")
            .and_then(Value::as_str)
            .map(str::to_string),
    };
    let reply = call(&config.recipe, &config.extract, &input)?;
    let mut out = summarize(&input.state, &reply);
    out["read"] = json!({ "tree_elements": elements, "screenshot": shot });
    if let Some(n) = out.get("note").and_then(Value::as_str) {
        notes.push(n.to_string());
    }
    if !notes.is_empty() {
        out["note"] = json!(notes.join(" "));
    }
    Ok(Output {
        text: serde_json::to_string_pretty(&out)?,
        image: None,
    })
}

/// The tree as Clairic reads it: a line saying what it is, then one line
/// per element.
fn tree_state(tree: &str) -> String {
    format!(
        "Accessibility tree of an app window. One element per line: [id] role \"name\" value=\"…\" @(x,y widthxheight) in window points, actions=…; children are indented under their parent. The image is a screenshot of the same window.\n{tree}"
    )
}

/// `fields` as given: an object, or JSON text of one (some clients send
/// nested objects as strings). Each must have a known type.
pub fn fields_arg(v: Option<&Value>) -> Result<Map<String, Value>> {
    let fields = match v {
        Some(Value::Object(m)) => m.clone(),
        Some(Value::String(s)) => match serde_json::from_str(s) {
            Ok(Value::Object(m)) => m,
