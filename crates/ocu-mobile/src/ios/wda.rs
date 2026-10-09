//! WebDriverAgent, Appium's XCUITest server: the only way to drive iOS
//! apps from outside, on simulators and devices alike. It runs on the
//! device as a UI-test runner app and serves HTTP.
//!
//! Simulators use the runner Appium publishes prebuilt, downloaded once.
//! Devices need a runner signed for them, so it is built from WDA's source
//! with the user's Apple development team, once per team.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context as _, Result};
use serde_json::{json, Value};

use crate::proc::{self, run, run_ok};

/// The WebDriverAgent release used, unless `OCU_WDA_VERSION` says another.
pub const VERSION: &str = "16.13.0";

pub const SIM_BUNDLE: &str = "com.facebook.WebDriverAgentRunner.xctrunner";

fn version() -> String {
    std::env::var("OCU_WDA_VERSION").unwrap_or_else(|_| VERSION.to_string())
}

fn http() -> ureq::Agent {
    ureq::Agent::config_builder()
        .http_status_as_error(false)
        .timeout_global(Some(Duration::from_secs(90)))
