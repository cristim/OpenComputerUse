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

use anyhow::{anyhow, bail, Result};
use futures_util::StreamExt as _;
use zbus::message::{Message, Type};
use zbus::zvariant::{ObjectPath, OwnedValue, Value};
use zbus::{Connection, MatchRule, MessageStream};

/// The name a desktop portal answers on.
pub const DESKTOP: &str = "org.freedesktop.portal.Desktop";
/// Where it is exported.
pub const DESKTOP_PATH: &str = "/org/freedesktop/portal/desktop";
/// The FileChooser interface, the one we answer rather than forward.
const FILE_CHOOSER: &str = "org.freedesktop.portal.FileChooser";
/// The interface a request is answered on.
const REQUEST: &str = "org.freedesktop.portal.Request";
const PROPERTIES: &str = "org.freedesktop.DBus.Properties";
/// The FileChooser portal version we present. 3 is the first with directories.
const VERSION: u32 = 3;

/// Real services forwarded to the user's bus, so the app keeps them. The
/// portal name itself is forwarded too (bar FileChooser), and is not listed
/// here because it is owned for interception, not only forwarding.
const FORWARD_NAMES: &[&str] = &[
    "org.freedesktop.secrets",       // the keyring
    "org.freedesktop.Notifications", // desktop notifications
    "org.a11y.Bus",                  // where the accessibility bus lives
    "org.freedesktop.ScreenSaver",   // inhibit, which media apps ask for
];

/// The portal's response codes.
mod response {
    pub const SUCCESS: u32 = 0;
    pub const CANCELLED: u32 = 1;
}

/// A chooser an app is waiting on.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Waiting {
    /// The request path the app was handed, which [`Portal::answer`] takes.
    pub token: String,
    pub save: bool,
    pub multiple: bool,
    /// A folder rather than files. With `save`, the folder `SaveFiles` saves
    /// into.
    pub folders: bool,
}

struct Pending {
    request: Waiting,
    /// The file names `SaveFiles` will write into the chosen folder.
    names: Vec<PathBuf>,
    /// The app the answer is addressed to, so its `Response` reaches it even
    /// though a signal is otherwise a broadcast.
    caller: Option<String>,
}

struct State {
    pending: HashMap<String, Pending>,
    next: u64,
}

/// Answers file choosers on a bus and reports which one is waiting. The
/// bridge thread does the talking; this is the handle the session holds.
pub struct Portal {
    state: Mutex<State>,
    /// Raw messages for the bridge to send on the private bus: the `Response`
    /// signals that answer choosers.
    out: tokio::sync::mpsc::UnboundedSender<Message>,
}

impl Portal {
    /// Gives the app a private bus with a file chooser portal on it, bridged
    /// to the user's real bus at `upstream` for everything else. Without an
    /// `upstream`, the services in [`FORWARD_NAMES`] are simply absent.
    ///
    /// Returns once the portal has claimed its name, so an app started after
    /// this finds it.
    pub fn start(private: &str, upstream: Option<String>) -> Result<Arc<Self>> {
        let (out, out_rx) = tokio::sync::mpsc::unbounded_channel();
        let portal = Arc::new(Portal {
            state: Mutex::new(State {
                pending: HashMap::new(),
                next: 0,
            }),
            out,
        });
        // A worker thread or two: a forwarded call awaits the real bus, and
        // the bridge keeps serving while it does.
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .map_err(|e| anyhow!("the portal needs an async runtime: {e}"))?;
        let bridge = Arc::downgrade(&portal);
        let private = private.to_string();
        let (ready, claimed) = std::sync::mpsc::channel();
        std::thread::Builder::new()
            .name("portal".into())
            .spawn(move || {
                runtime.block_on(async move {
                    match connect(&private, upstream.as_deref()).await {
                        Ok(buses) => {
                            let _ = ready.send(Ok(()));
                            run(buses, bridge, out_rx).await;
                        }
                        Err(e) => {
                            let _ = ready.send(Err(e));
                        }
                    }
                });
            })
            .map_err(|e| anyhow!("starting the portal's thread: {e}"))?;
        claimed
            .recv_timeout(Duration::from_secs(10))
            .map_err(|_| anyhow!("the portal did not claim {DESKTOP} in time"))??;
        Ok(portal)
    }

    /// The chooser the app is waiting on, if any. There is at most one: a
    /// newer request cancels the older.
    pub fn waiting(&self) -> Option<Waiting> {
        self.state
            .lock()
            .ok()?
            .pending
            .values()
            .next()
            .map(|p| p.request.clone())
    }

    /// Answers the chooser `token` names with `paths`; none cancels it.
    pub fn answer(&self, token: &str, paths: &[PathBuf]) -> Result<()> {
        let p = {
            let mut state = self
                .state
                .lock()
                .map_err(|_| anyhow!("the portal's lock is poisoned"))?;
            let seen = state
                .pending
                .get(token)
                .ok_or_else(|| anyhow!("the app is not asking for a file"))?;
            check(&seen.request, paths)?;
            state.pending.remove(token).expect("just seen")
        };

        let uris: Vec<String> = match paths {
            // SaveFiles answers with the files it will write, not the folder.
            [dir] if p.request.save && p.request.folders => {
                p.names.iter().map(|n| file_uri(&dir.join(n))).collect()
            }
            _ => paths.iter().map(|p| file_uri(p)).collect(),
        };
        let signal = if paths.is_empty() {
            response_signal(token, p.caller.as_deref(), response::CANCELLED, &[])?
        } else {
            response_signal(token, p.caller.as_deref(), response::SUCCESS, &uris)?
        };
        self.out
            .send(signal)
            .map_err(|_| anyhow!("the portal's bus is gone"))
    }

    /// Records a file-chooser request, returning the path the app waits on
    /// and the tokens of any older request now cancelled.
    fn record(
        &self,
        caller: Option<&str>,
        token: String,
        save: bool,
        multiple: bool,
        folders: bool,
        names: Vec<PathBuf>,
    ) -> Vec<Pending> {
        let mut state = self.state.lock().expect("the portal's lock");
        let superseded: Vec<Pending> = state.pending.drain().map(|(_, p)| p).collect();
        state.pending.insert(
            token.clone(),
            Pending {
                request: Waiting {
                    token,
                    save,
                    multiple,
                    folders,
                },
                names,
                caller: caller.map(str::to_owned),
            },
        );
        superseded
    }

    fn forget(&self, token: &str) {
        if let Ok(mut state) = self.state.lock() {
            state.pending.remove(token);
        }
    }

    fn next_token(&self, caller: Option<&str>, handle: Option<&str>) -> String {
        let n = {
            let mut state = self.state.lock().expect("the portal's lock");
            state.next += 1;
            state.next
        };
        request_path(caller, handle, n)
    }
}

/// Checks paths against what a chooser said it would take.
fn check(request: &Waiting, paths: &[PathBuf]) -> Result<()> {
    if request.save && request.folders {
        return match paths {
            [] => Ok(()),
            [dir] if dir.is_dir() => Ok(()),
            [dir] => bail!("there is no folder {}", dir.display()),
            _ => bail!("the app asks for one folder to save into"),
        };
    }
    crate::paths::check_answer(paths, request.save, request.multiple)
}

/// `file:///a/b`, percent-encoded, the form the portal's results take.
pub fn file_uri(path: &Path) -> String {
    #[cfg(unix)]
    let bytes = std::os::unix::ffi::OsStrExt::as_bytes(path.as_os_str()).to_vec();
    #[cfg(not(unix))]
    let bytes = path.to_string_lossy().into_owned().into_bytes();
    let mut uri = String::from("file://");
    for byte in bytes {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' | b'/' => {
                uri.push(byte as char)
            }
            _ => uri.push_str(&format!("%{byte:02X}")),
        }
    }
    uri
}

/// The request path the spec has a client expect, so one that subscribes
/// before its call returns still hears the answer: `.../request/SENDER/TOKEN`,
/// with the sender's unique name stripped of `:` and its dots made `_`.
fn request_path(sender: Option<&str>, token: Option<&str>, n: u64) -> String {
    let valid =
        |s: &&str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_');
    let sender = sender
        .map(|s| s.trim_start_matches(':').replace('.', "_"))
        .filter(|s| valid(&s.as_str()))
        .unwrap_or_else(|| "ocu".into());
    match token.filter(valid) {
        Some(token) => format!("{DESKTOP_PATH}/request/{sender}/{token}"),
        None => format!("{DESKTOP_PATH}/request/{sender}/ocu{n}"),
    }
}

/// The `Response` signal that answers a chooser: `(code, {"uris": [...]})` on
/// the request path, addressed to the app that asked.
fn response_signal(
    token: &str,
    caller: Option<&str>,
    code: u32,
    uris: &[String],
) -> Result<Message> {
    // Always given, even empty: GTK 3 reads `uris` without checking it is
    // there, and crashes on a cancel that leaves it out.
    let results = HashMap::from([("uris", Value::from(uris.to_vec()))]);
    let mut builder = Message::signal(token, REQUEST, "Response")?;
    if let Some(caller) = caller {
        builder = builder.destination(caller)?;
    }
    Ok(builder.build(&(code, results))?)
}

// ------------------------------------------------------------ the bridge

/// The two buses the bridge works between.
struct Buses {
    /// The app's private bus, where we own the names.
    private: Connection,
    /// The user's real bus, or none when there was nothing to bridge to.
    upstream: Option<Connection>,
}

/// Connects both buses, claims the portal and forwarded names on the private
/// one, and subscribes to the signals worth relaying from the real one.
async fn connect(private: &str, upstream: Option<&str>) -> Result<Buses> {
    // No interface is served: with the object server idle, zbus hands every
    // incoming call to our own stream instead of answering it itself.
    let private = zbus::connection::Builder::address(private)?
        .build()
        .await
        .map_err(|e| anyhow!("connecting to the private bus: {e}"))?;
    for name in std::iter::once(DESKTOP).chain(FORWARD_NAMES.iter().copied()) {
        private
            .request_name(name)
            .await
            .map_err(|e| anyhow!("asking for {name} on the private bus: {e}"))?;
    }

    let upstream = match upstream {
        Some(address) => {
            let conn = zbus::connection::Builder::address(address)?
                .build()
                .await
                .map_err(|e| anyhow!("connecting to the user's bus at {address}: {e}"))?;
            subscribe(&conn).await?;
            Some(conn)
        }
        None => None,
    };
    log::info!("answering file choosers on {private:?}, forwarding the rest");
    Ok(Buses { private, upstream })
}

/// Asks the real bus for the signals the app will want relayed: a forwarded
/// request's `Response`, and signals from the services we forward.
async fn subscribe(upstream: &Connection) -> Result<()> {
    let dbus = zbus::fdo::DBusProxy::new(upstream)
        .await
        .map_err(|e| anyhow!("talking to the real bus: {e}"))?;
    let add = |rule: MatchRule<'static>| {
        let dbus = dbus.clone();
        async move {
            dbus.add_match_rule(rule)
                .await
                .map_err(|e| anyhow!("subscribing to a relayed signal: {e}"))
        }
    };
    add(MatchRule::builder()
        .msg_type(Type::Signal)
        .interface(REQUEST)?
        .build())
    .await?;
    for name in FORWARD_NAMES {
        add(MatchRule::builder()
            .msg_type(Type::Signal)
            .sender(*name)?
            .build())
        .await?;
    }
    Ok(())
}

/// The bridge loop: answer file choosers, forward the rest, relay what comes
/// back, and send out the `Response` signals that answer choosers. Ends when
/// the private bus or the [`Portal`] goes. It holds the portal weakly, since
/// a strong handle would keep `out` open and the loop alive forever.
async fn run(
    buses: Buses,
    portal: Weak<Portal>,
    mut out: tokio::sync::mpsc::UnboundedReceiver<Message>,
) {
    let mut from_app = MessageStream::from(&buses.private);
    let mut from_real = buses.upstream.as_ref().map(MessageStream::from);
    // Forwarded calls, by the serial they went out on, so a reply can be sent
    // back to the app that is waiting. Local to the one task that reads both
    // buses, so it needs no lock.
    let mut forwarded: HashMap<NonZeroU32, Message> = HashMap::new();

    loop {
        tokio::select! {
            msg = from_app.next() => match (msg, portal.upgrade()) {
                (Some(Ok(msg)), Some(portal)) => {
                    handle_from_app(&buses, &portal, &mut forwarded, msg).await;
                }
                (Some(Err(e)), Some(_)) => log::warn!("reading the private bus: {e}"),
                _ => break,
            },
            Some(Ok(msg)) = next_opt(&mut from_real), if from_real.is_some() => {
                relay_from_real(&buses.private, &mut forwarded, msg).await;
            }
            answer = out.recv() => match answer {
                Some(signal) => {
                    if let Err(e) = buses.private.send(&signal).await {
                        log::warn!("the app stopped waiting for its file: {e}");
                    }
                }
                None => break,
            },
        }
    }
}

/// Awaits the next message on an optional stream, pending forever when there
/// is none, so the bridge's `select!` can leave the real bus out cleanly.
async fn next_opt(stream: &mut Option<MessageStream>) -> Option<zbus::Result<Message>> {
    match stream {
        Some(s) => s.next().await,
        None => std::future::pending().await,
    }
}

/// A call from the app: answered here if it is a file chooser, otherwise
/// forwarded to the real bus.
async fn handle_from_app(
    buses: &Buses,
    portal: &Arc<Portal>,
    forwarded: &mut HashMap<NonZeroU32, Message>,
    msg: Message,
) {
    // Owned up front, so the borrow of `msg` ends before it is forwarded.
