//! One Android app under control. With the shell helper (OpenComputerUse's
//! APK) the app runs on a private virtual display, so the phone's own
//! screen is left alone and the app keeps working while the phone is
//! locked; without it, or with `main_display`, it runs on the phone's
//! screen and is driven with adb's `input`, `screencap` and `uiautomator`.
//!
//! Coordinates are points (density-independent pixels), the grid of the
//! session's screenshots, whatever the device's pixel density.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::Duration;

use anyhow::{bail, Context as _, Result};
use serde_json::json;

use ocu_core::keys::{Chord, Key, NamedKey};
use ocu_core::{
    Action, Description, LaunchSpec, MouseButton, Rect, Screenshot, Session, TreeOptions, UiNode,
    WindowInfo,
};

use super::helper::Helper;
use super::tree;
use super::Adb;
use crate::elements::Elements;
use crate::keys::{self, Button, Press};
use crate::lease::Lease;
