//! One iOS app under control through WebDriverAgent, on a simulator or a
//! device. Coordinates are points, WebDriverAgent's own grid; screenshots
//! are scaled down from pixels to match.

use std::collections::BTreeMap;
use std::time::Duration;

use anyhow::{bail, Context as _, Result};
use base64::Engine as _;
use serde_json::{json, Value};

use ocu_core::keys::{Chord, Key, NamedKey};
use ocu_core::{
    Action, Description, LaunchSpec, MouseButton, Rect, Screenshot, Session, TreeOptions, UiNode,
    WindowInfo,
};

use super::tree;
use super::wda::Wda;
use crate::elements::Elements;
use crate::keys::{self, Button, Press};
use crate::lease::Lease;
use crate::picture;

pub struct IosSession {
    wda: Wda,
    bundle: String,
    /// The app wasn't running before, so it is quit at the end.
    started: bool,
    /// Pixels per point.
    scale: f64,
    size: (f64, f64),
    elements: Elements,
    backend: &'static str,
    notes: BTreeMap<String, String>,
    closed: bool,
    _lease: Lease<String>,
}

impl IosSession {
    pub fn start(
        lease: Lease<String>,
        spec: &LaunchSpec,
        backend: &'static str,
        mut notes: BTreeMap<String, String>,
    ) -> Result<Self> {
        if spec.active_window {
            bail!("on iOS, start an app by its bundle id (com.apple.Preferences) rather than attaching to the window in front");
        }
        let bundle = spec.app.trim().to_string();
        if bundle.is_empty() || bundle.contains('/') {
            bail!("name the app by its bundle id, such as com.apple.mobilesafari (the *_apps tools list them)");
        }
        let mut wda = Wda::new(&lease.value);
        let screen = wda.call("/wda/screen", None)?;
        let scale = screen["scale"].as_f64().unwrap_or(1.0).max(1.0);
        let size = wda.call("/window/size", None)?;
        let size = (
            size["width"].as_f64().unwrap_or(0.0),
            size["height"].as_f64().unwrap_or(0.0),
        );
        // 1 not running, 2 suspended, 3 in the background, 4 in front;
        // 0 when iOS has never heard of it.
        let state = wda
            .call("/wda/apps/state", Some(json!({ "bundleId": bundle })))?
            .as_u64()
            .unwrap_or(0);
        let started = state <= 1;
        if started {
            wda.call(
                "/wda/apps/launch",
                Some(json!({
                    "bundleId": bundle,
                    "arguments": spec.args,
                    "environment": spec.env,
                })),
            )
            .with_context(|| {
                format!("launching {bundle} (is it installed? the *_apps tools list what is)")
            })?;
        } else {
            wda.call("/wda/apps/activate", Some(json!({ "bundleId": bundle })))?;
            notes.insert(
                "attached".into(),
                "already running; it is left running when the session ends".into(),
            );
        }
        notes.insert("webdriveragent".into(), lease.value.clone());
        Ok(Self {
            wda,
            bundle,
            started,
            scale,
            size,
            elements: Elements::default(),
            backend,
            notes,
            closed: false,
            _lease: lease,
        })
    }

    fn tap(&mut self, x: f64, y: f64) -> Result<()> {
        self.wda.call("/wda/tap", Some(json!({ "x": x, "y": y })))?;
        Ok(())
    }

    /// A finger from `from` to `to`, resting `hold_ms` first (a long hold
    /// picks things up to drag; a short one scrolls).
    fn swipe(&mut self, from: (f64, f64), to: (f64, f64), hold_ms: u64, ms: u64) -> Result<()> {
        let actions = json!({ "actions": [ {
            "type": "pointer",
            "id": "finger",
            "parameters": { "pointerType": "touch" },
            "actions": [
                { "type": "pointerMove", "duration": 0, "x": from.0, "y": from.1 },
                { "type": "pointerDown", "button": 0 },
                { "type": "pause", "duration": hold_ms },
                { "type": "pointerMove", "duration": ms, "x": to.0, "y": to.1 },
                { "type": "pointerUp", "button": 0 },
            ],
        } ] });
        self.wda.call("/actions", Some(actions))?;
        Ok(())
    }

    fn type_text(&mut self, text: &str) -> Result<()> {
        if !text.is_empty() {
            self.wda
                .call("/wda/keys", Some(json!({ "value": [text] })))?;
        }
        Ok(())
    }

    fn press(&mut self, keys: &str) -> Result<()> {
        for p in keys::parse(keys)? {
            match p {
                Press::Button(Button::Home) => {
                    self.wda.post("/wda/homescreen", json!({}))?;
                }
                Press::Button(Button::VolumeUp) => {
                    self.wda
                        .call("/wda/pressButton", Some(json!({ "name": "volumeUp" })))?;
                }
                Press::Button(Button::VolumeDown) => {
                    self.wda
                        .call("/wda/pressButton", Some(json!({ "name": "volumeDown" })))?;
                }
                Press::Button(Button::Power) => {
                    self.wda.call("/wda/lock", Some(json!({})))?;
                }
                Press::Button(b) => bail!(
                    "iOS has no {b:?} button; swipe from the left edge to go back, or press home"
                ),
                Press::Chord(c) => {
                    let s = chord_text(&c)?;
                    self.type_text(&s)?;
                }
            }
        }
        Ok(())
    }

    /// WebDriverAgent's id for an element of the last tree.
    fn find(&mut self, element: &str) -> Result<String> {
        let index = *self
            .elements
            .get(element)?
            .path
            .first()
            .context("that element can't be looked up; read the tree again")?;
        let v = self.wda.call(
            "/element",
            Some(json!({ "using": "xpath", "value": format!("(//*)[{index}]") })),
        )?;
        v.get("ELEMENT")
            .or_else(|| v.get("element-6066-11e4-a52e-4f735466cecf"))
            .and_then(Value::as_str)
            .map(str::to_string)
            .context("WebDriverAgent didn't find the element; read the tree again")
    }

    fn element_action(&mut self, element: &str, name: Option<&str>) -> Result<()> {
        let el = self.elements.get(element)?.clone();
        let (cx, cy) = el.frame.center();
        match name.unwrap_or("press").to_ascii_lowercase().as_str() {
            "press" | "click" | "tap" | "focus" | "pick" | "confirm" => {
                // Its own tap when it can be found; the spot otherwise.
                let tapped = self.find(element).and_then(|id| {
                    self.wda
                        .call(&format!("/element/{id}/click"), Some(json!({})))
                });
                if tapped.is_err() {
                    self.tap(cx, cy)?;
                }
                Ok(())
            }
            "longpress" | "long_press" | "showmenu" => {
                self.wda.call(
                    "/wda/touchAndHold",
                    Some(json!({ "x": cx, "y": cy, "duration": 1.0 })),
                )?;
                Ok(())
            }
            dir @ ("scrollforward" | "scroll_forward" | "scrollbackward" | "scroll_backward") => {
                let f = el.frame;
                let (top, bottom) = (f.y + f.height * 0.25, f.y + f.height * 0.75);
                if dir.contains("forward") {
                    self.swipe((cx, bottom), (cx, top), 50, 300)
                } else {
                    self.swipe((cx, top), (cx, bottom), 50, 300)
                }
            }
            dir @ ("increment" | "decrement") => {
                let id = self.find(element)?;
                let direction = if dir == "increment" { "right" } else { "left" };
                self.wda.call(
                    &format!("/wda/element/{id}/swipe"),
                    Some(json!({ "direction": direction })),
                )?;
                Ok(())
            }
            other => bail!(
                "unknown action \"{other}\"; iOS elements take press, focus, longpress, \
                 scrollforward, scrollbackward, increment, decrement"
            ),
        }
    }

    fn set_value(&mut self, element: &str, value: &str) -> Result<()> {
        let el = self.elements.get(element)?.clone();
        let direct = self.find(element).and_then(|id| {
            self.wda
                .call(&format!("/element/{id}/clear"), Some(json!({})))?;
            self.wda.call(
                &format!("/element/{id}/value"),
                Some(json!({ "value": [value] })),
            )
        });
        if direct.is_ok() {
            return Ok(());
        }
        // Some fields turn into another on focus (Safari's address bar):
        // tap it, delete what was there, and type.
        let (cx, cy) = el.frame.center();
        self.tap(cx, cy)?;
        std::thread::sleep(Duration::from_millis(400));
        if el.value_len > 0 {
            self.type_text(&"\u{8}".repeat(el.value_len))?;
        }
        self.type_text(value)
    }
}
