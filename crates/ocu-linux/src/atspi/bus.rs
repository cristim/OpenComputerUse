//! The bus half of AT-SPI. Toolkits export their trees to whoever owns
//! `org.a11y.atspi.Registry` on the accessibility bus. Each session gets a
//! private bus for that ([`ocu_core::portal::Bus`]), handed to its app as
//! `AT_SPI_BUS_ADDRESS`, and this process is the registry on it: it answers
//! each app's `Embed` and keeps the list. Reading a tree is then plain
//! method calls on the app's objects. Nothing else is on the bus, so
//! sessions never see each other's apps, and no desktop session or
//! `at-spi2-registryd` is needed.
//!
//! The registry and the calls run on a small shared async runtime, so an
//! app registering mid-walk is still answered. Calls are made a level of
//! the tree at a time, many at once, each with a timeout, and the walk
//! stops at its node budget or deadline: a busy or hung app slows a read
//! but never stalls the display or input, which never wait on it.

use std::collections::HashSet;
use std::future::Future;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Result};
use futures_util::stream::{self, StreamExt as _};
use zbus::message::Header;
use zbus::zvariant::{OwnedObjectPath, OwnedValue, Value};
use zbus::Connection;

use ocu_core::{Action, MouseButton, TreeOptions, UiNode, WindowInfo};

use super::map::{self, Interfaces, Mapped, Raw, States};
use crate::launch::EnvChange;

const REGISTRY: &str = "org.a11y.atspi.Registry";
const ROOT: &str = "/org/a11y/atspi/accessible/root";
const NULL: &str = "/org/a11y/atspi/null";
const ACCESSIBLE: &str = "org.a11y.atspi.Accessible";
const COMPONENT: &str = "org.a11y.atspi.Component";
const ACTION: &str = "org.a11y.atspi.Action";
const PROPERTIES: &str = "org.freedesktop.DBus.Properties";

/// How long one call may take, and a whole read.
const CALL: Duration = Duration::from_secs(2);
const WALK: Duration = Duration::from_secs(10);
/// Elements read at once. The app answers them in turn on its main loop;
/// this only saves the round trips.
const CONCURRENT: usize = 48;
/// The longest text a field's value shows.
const MAX_TEXT: usize = 2000;

/// An object on the bus: its connection's name and its path.
type ObjRef = (String, OwnedObjectPath);

fn runtime() -> &'static tokio::runtime::Runtime {
    static RT: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
    RT.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("atspi")
            .enable_all()
            .build()
            .expect("an async runtime for AT-SPI")
    })
}

/// `ATSPI_COORD_TYPE_WINDOW`: frames within the toplevel. Wayland has no
/// screen positions, and GTK 4 reports wrong ones on X11 too.
const WINDOW_COORDS: u32 = 1;

/// Apps that have embedded themselves, newest last.
type Apps = Arc<Mutex<Vec<ObjRef>>>;

/// The registry's `Socket`, which apps call to join.
struct Socket {
    apps: Apps,
}

#[zbus::interface(name = "org.a11y.atspi.Socket")]
impl Socket {
    /// An app announces its root; the registry's root is its parent.
    async fn embed(
        &self,
        #[zbus(header)] header: Header<'_>,
        plug: ObjRef,
    ) -> ((String, OwnedObjectPath),) {
        let name = header
            .sender()
            .map(|s| s.to_string())
            .unwrap_or_else(|| plug.0.clone());
        log::info!("{name} registered its accessibility tree");
        let mut apps = self.apps.lock().unwrap();
        apps.retain(|a| a.0 != name);
        apps.push((name, plug.1));
        ((REGISTRY.into(), OwnedObjectPath::try_from(ROOT).unwrap()),)
    }

    async fn unembed(&self, plug: ObjRef) {
        self.apps.lock().unwrap().retain(|a| a.0 != plug.0);
    }
}

/// The registry's event list, which toolkits ask for so they only send
/// events someone wants. Nobody here listens to any.
struct Events;

#[zbus::interface(name = "org.a11y.atspi.Registry")]
impl Events {
    async fn get_registered_events(&self) -> Vec<(String, String)> {
        Vec::new()
    }
}

/// A session's accessibility: its bus, the registry on it, and the
/// elements of the last tree read.
pub struct A11y {
    bus: Arc<ocu_core::portal::Bus>,
    conn: Connection,
    apps: Apps,
    last: Option<Read>,
}

/// The last tree read, for acting on its elements by id.
struct Read {
    window: u64,
    /// Subtracted from frames to put them in the window's coordinates.
    origin: (f64, f64),
    refs: Vec<ObjRef>,
    raws: Vec<Raw>,
    elements: Vec<Mapped>,
}

/// Something a session does with its own input after an element action:
/// what AT-SPI could not do directly.
pub struct Fallback {
    pub window: u64,
    pub actions: Vec<Action>,
}

impl A11y {
    /// Starts the session's accessibility bus and becomes its registry.
    /// Needs `dbus-daemon`.
    pub fn start() -> Result<Self> {
        let bus = ocu_core::portal::Bus::start()?;
        let apps: Apps = Arc::default();
        let address = bus.address().to_string();
        let socket = Socket { apps: apps.clone() };
        let conn = runtime().block_on(async move {
            let conn = zbus::connection::Builder::address(address.as_str())?
                .serve_at(ROOT, socket)?
                .serve_at("/org/a11y/atspi/registry", Events)?
                .build()
                .await?;
            conn.request_name(REGISTRY).await?;
            zbus::Result::Ok(conn)
        });
        let conn = conn.map_err(|e| anyhow!("becoming the accessibility registry: {e}"))?;
        Ok(Self {
            bus,
            conn,
            apps,
            last: None,
        })
    }

    /// What the app needs in its environment to export its tree here.
    pub fn env(&self) -> Vec<EnvChange> {
        crate::launch::a11y_env(self.bus.address())
    }

    pub fn address(&self) -> &str {
        self.bus.address()
    }

    fn block_on<F: Future>(&self, f: F) -> F::Output {
        runtime().block_on(f)
    }

    /// Reads `window`'s tree. Ids stay good until the next read.
    pub fn tree(&mut self, window: &WindowInfo, opts: &TreeOptions) -> Result<UiNode> {
        // A freshly started app may not have registered yet.
        let deadline = Instant::now() + Duration::from_secs(5);
        let apps = loop {
            let apps = self.apps.lock().unwrap().clone();
            if !apps.is_empty() || Instant::now() > deadline {
                break apps;
            }
            std::thread::sleep(Duration::from_millis(100));
        };
        if apps.is_empty() {
            bail!(
                "the app has not registered an accessibility tree: its toolkit may not support \
                 AT-SPI, or ignored AT_SPI_BUS_ADDRESS; use screenshots and coordinates"
            );
        }
        let conn = self.conn.clone();
        let (refs, raws) = self.block_on(async {
            let root = find_window(&conn, &apps, window).await?;
            anyhow::Ok(walk(&conn, root, opts).await)
        })?;
        // Less the toplevel's own position in them: a client-side shadow.
        let origin = raws[0]
            .extents
            .map_or((0.0, 0.0), |(x, y, _, _)| (x as f64, y as f64));
        let mut elements = Vec::new();
        let tree = map::build(&raws, 0, origin, &mut elements);
        self.last = Some(Read {
            window: window.id,
            origin,
            refs,
            raws,
            elements,
        });
        Ok(tree)
    }

    /// An element of the last read: its reference, what it was, and how.
    fn element(&self, id: &str) -> Result<(&Read, &ObjRef, &Raw, &Mapped)> {
        let read = self
            .last
            .as_ref()
            .ok_or_else(|| anyhow!("read the tree first (get_ui_tree)"))?;
        let n: usize = id
            .trim_start_matches('e')
            .parse()
            .map_err(|_| anyhow!("\"{id}\" is not an element id"))?;
        let mapped = read
            .elements
            .get(n)
            .ok_or_else(|| anyhow!("no element {id}; read the tree again"))?;
        Ok((
            read,
            &read.refs[mapped.index],
            &read.raws[mapped.index],
            mapped,
        ))
    }

    /// The window `id` is in, and its centre there, asked afresh so a
    /// scrolled element is found where it is now.
    pub fn center(&self, id: &str) -> Result<(u64, f64, f64)> {
        let (read, r, _, mapped) = self.element(id)?;
        let fresh = self
            .block_on(extents(&self.conn, r))
            .filter(|&(_, _, w, h)| w > 0 && h > 0)
            .map(|(x, y, w, h)| ocu_core::Rect {
                x: x as f64 - read.origin.0,
                y: y as f64 - read.origin.1,
                width: w as f64,
                height: h as f64,
            });
        let frame = fresh
            .or(mapped.frame)
            .ok_or_else(|| anyhow!("{id} has no position on screen"))?;
        let (x, y) = frame.center();
        Ok((read.window, x, y))
    }

    fn click(&self, id: &str) -> Result<Fallback> {
        let (window, x, y) = self.center(id)?;
        Ok(Fallback {
            window,
            actions: vec![Action::Click {
                x,
                y,
                button: MouseButton::Left,
                count: 1,
                modifiers: None,
            }],
        })
    }

    /// Does an element action, set_value or focus through AT-SPI, or says
    /// what input to use instead when the element can't take it that way.
    pub fn perform(&self, action: &Action) -> Result<Option<Fallback>> {
        match action {
            Action::ElementAction { element, name } => {
                let wanted = name.as_deref().unwrap_or("press");
                let (_, r, raw, _) = self.element(element)?;
                let known = map::find_action(&raw.actions, wanted);
                match (known, map::action(wanted).as_str()) {
                    (Some(i), _) => {
                        let done: bool =
                            self.block_on(call(&self.conn, r, ACTION, "DoAction", &(i as i32,)))?;
                        if !done {
                            bail!("{element} refused \"{wanted}\"");
                        }
                        Ok(None)
                    }
                    (None, "increment" | "decrement") if raw.interfaces.value => {
                        self.block_on(step(&self.conn, r, wanted.contains("incr")))?;
                        Ok(None)
                    }
                    (None, "focus") => self.focus(element),
                    // A press is a click, for elements that don't say.
                    (None, "press") => Ok(Some(self.click(element)?)),
                    (None, _) => {
                        let mut names: Vec<String> =
                            raw.actions.iter().map(|a| map::action(a)).collect();
                        if raw.interfaces.value {
                            names.extend(["increment".into(), "decrement".into()]);
                        }
                        bail!(
                            "{element} has no action \"{wanted}\" (it has: {})",
                            if names.is_empty() {
                                "none".into()
                            } else {
                                names.join(", ")
                            }
                        )
                    }
                }
            }
            Action::Focus { element } => self.focus(element),
            Action::SetValue { element, value } => {
                let (read, r, raw, mapped) = self.element(element)?;
                if raw.interfaces.editable_text {
                    let set: zbus::Result<bool> = self.block_on(call(
                        &self.conn,
                        r,
                        "org.a11y.atspi.EditableText",
                        "SetTextContents",
                        &(value.as_str(),),
                    ));
                    if set.unwrap_or(false) {
                        return Ok(None);
                    }
                } else if raw.interfaces.value {
                    let v: f64 = value
                        .trim()
                        .parse()
                        .map_err(|_| anyhow!("{element} takes a number"))?;
                    self.block_on(set_number(&self.conn, r, v))?;
                    return Ok(None);
                }
                if !map::takes_text(&mapped.role) {
                    bail!("{element} ({}) has no value to set", mapped.role);
                }
                // Typed in, as a person would: focused, emptied, filled.
                let mut then = match self.focus(element)? {
                    Some(f) => f.actions,
                    None => Vec::new(),
                };
                then.push(Action::PressKey {
                    keys: "ctrl+a".into(),
