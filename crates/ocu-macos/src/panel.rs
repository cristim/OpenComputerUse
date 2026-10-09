//! Open and save panels. AppKit draws them in a process of their own,
//! `com.apple.appkit.xpc.openAndSavePanelService`, and shows that process's
//! window inside one the app keeps for it, with the same frame. The app's
//! accessibility tree reaches into the panel, but input sent to the app
//! never gets there: it goes to the service's window instead. Neither
//! window captures on its own; the app's, composed as the screen draws it,
//! does ([`crate::capture::capture_composed`]).
//!
//! [`answer`] fills the panel in without the pointer: the "Go to" sheet
//! takes the path, command-clicks add more files, and the default button
//! is pressed through accessibility.

use std::collections::HashMap;
use std::ffi::c_void;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::thread::sleep;
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Result};
use objc2_core_foundation::{
    CFArray, CFBoolean, CFDictionary, CFNumber, CFString, CFType, CGPoint, CGRect,
};
use objc2_core_graphics::{CGWindowListCopyWindowInfo, CGWindowListOption};

use ocu_core::keys::{parse_chords, Modifiers};
use ocu_core::{MouseButton, WindowInfo};

use crate::ax::{self, Element};
use crate::input::{self, Target};

/// The service's window showing inside one of the app's windows.
#[derive(Clone, Copy, Debug)]
pub struct Remote {
    pub pid: i32,
    pub window: u32,
}

fn get<'a>(dict: &'a CFDictionary, key: &str) -> Option<&'a CFType> {
    let key = CFString::from_str(key);
    let v = unsafe { dict.value((&*key as *const CFString).cast::<c_void>()) };
    (!v.is_null()).then(|| unsafe { &*(v as *const CFType) })
}

fn num(dict: &CFDictionary, key: &str) -> Option<f64> {
    let n = get(dict, key)?.downcast_ref::<CFNumber>()?;
    n.as_f64().or_else(|| n.as_i64().map(|i| i as f64))
}

/// Whether `pid` is a panel service, remembered per pid: a service lives
/// as long as the app it serves.
fn is_panel_service(pid: i32) -> bool {
    static KNOWN: Mutex<Option<HashMap<i32, bool>>> = Mutex::new(None);
    let mut known = KNOWN.lock().unwrap();
    let known = known.get_or_insert_with(HashMap::new);
    *known.entry(pid).or_insert_with(|| {
        let mut buf = vec![0u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
        let n = unsafe { libc::proc_pidpath(pid, buf.as_mut_ptr().cast(), buf.len() as u32) };
        n > 0 && String::from_utf8_lossy(&buf[..n as usize]).contains("openAndSavePanelService")
    })
}

/// The panel showing in each of `windows`, keyed by the app's window id:
/// a panel service window with exactly the frame of one of them.
pub fn remotes(windows: &[WindowInfo]) -> HashMap<u64, Remote> {
    let mut out = HashMap::new();
    if windows.is_empty() {
        return out;
    }
    let Some(list) = CGWindowListCopyWindowInfo(CGWindowListOption::OptionAll, 0) else {
        return out;
    };
    let list: &CFArray<CFDictionary> = unsafe { list.cast_unchecked() };
    for dict in list.iter() {
