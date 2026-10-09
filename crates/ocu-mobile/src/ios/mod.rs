//! iOS: simulators through `simctl`, iPhones and iPads through `devicectl`,
//! and both driven through WebDriverAgent. Needs Xcode, so macOS only.

pub mod session;
pub mod tree;
pub mod wda;

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use anyhow::{anyhow, bail, Context as _, Result};
use serde_json::{json, Value};

use crate::lease::Leases;
use crate::proc::{self, run, run_ok};

fn xcrun() -> Command {
    Command::new("/usr/bin/xcrun")
}

/// Whether Xcode (not just the command-line tools) is installed: simctl
/// and devicectl come with it.
pub fn xcode_installed() -> bool {
    let mut c = xcrun();
    c.args(["--find", "simctl"]);
    run(c, Duration::from_secs(10)).is_ok_and(|o| o.status.success())
}

fn need_xcode() -> Result<()> {
    if !xcode_installed() {
        bail!("iOS needs Xcode: install it from the App Store, open it once, then run `sudo xcode-select -s /Applications/Xcode.app`");
    }
    Ok(())
}

#[derive(Clone, Debug)]
pub struct Simulator {
    pub udid: String,
    pub name: String,
    /// "iOS 26.3"
    pub runtime: String,
    /// "Booted", "Shutdown", …
    pub state: String,
}

impl Simulator {
    pub fn booted(&self) -> bool {
        self.state == "Booted"
    }
}

pub fn simulators() -> Result<Vec<Simulator>> {
    need_xcode()?;
    let mut c = xcrun();
    c.args(["simctl", "list", "devices", "available", "-j"]);
    let v: Value = serde_json::from_slice(&run_ok(c, Duration::from_secs(30))?.stdout)?;
    let mut sims = Vec::new();
    if let Some(runtimes) = v["devices"].as_object() {
        for (runtime, list) in runtimes {
            // "com.apple.CoreSimulator.SimRuntime.iOS-26-3" → "iOS 26.3"
            let pretty = runtime
                .rsplit('.')
                .next()
                .unwrap_or(runtime)
                .replacen('-', " ", 1)
                .replace('-', ".");
            for d in list.as_array().into_iter().flatten() {
                sims.push(Simulator {
                    udid: d["udid"].as_str().unwrap_or_default().into(),
                    name: d["name"].as_str().unwrap_or_default().into(),
                    runtime: pretty.clone(),
                    state: d["state"].as_str().unwrap_or_default().into(),
                });
            }
        }
    }
    // Newest runtime first, so "the first iPhone" is a current one.
