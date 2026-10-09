//! The xdg-desktop-portal FileChooser, answered by the agent, in front of a
//! private session bus that otherwise forwards to the user's real one.
//!
//! An app told to use the portal (GTK with `GTK_USE_PORTAL=1`, Qt with
//! `QT_QPA_PLATFORMTHEME=xdgdesktopportal`, Chromium whenever a portal is on
//! the bus) calls `OpenFile`, `SaveFile` or `SaveFiles`, gets back a request
//! path, and waits for a `Response` signal on it. We answer that signal
//! ourselves, so nothing is drawn.
//!
//! The app runs on a session bus of its own ([`Bus`]), so a plain private bus
//! would cut it off from the keyring, notifications and the rest. Instead a
//! bridge owns the portal name and a short list of real services on the
//! private bus and forwards every call it does not answer itself to the
//! user's real bus, relaying replies and signals back. File-chooser calls are
//! intercepted; everything else is the real thing.
//!
//! A forwarded call that carries file descriptors is refused rather than
//! mis-forwarded: the bridge copies message bytes, not fds. The calls that
//! matter here (the keyring, text notifications, the a11y bus address, the
//! portal's own `Settings` and `OpenURI`-by-uri) carry none.
//!
//! Nothing here is Linux-specific, which lets the tests run anywhere
//! `dbus-daemon` does.

use std::collections::HashMap;
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;
