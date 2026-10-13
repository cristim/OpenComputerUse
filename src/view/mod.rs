//! The live view: an HTTP server, off by default, through which a person
//! watches a session's window and takes over from the agent, and an app
//! can list, start and end sessions. Every request needs the view token.
//! The README's "Live view" section is the protocol's reference.
//!
//! Each WebSocket gets a thread of its own, which sends pictures when they
//! change and passes input on. Sessions started here run on one long-lived
//! worker thread, since on Linux an app dies with the thread that started
//! it.

pub mod protocol;

use std::collections::BTreeMap;
use std::io::{Read as _, Write as _};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::{mpsc, Arc, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context as _, Result};
use serde_json::{json, Value};
use tungstenite::protocol::Role;
use tungstenite::{Message, WebSocket};

use ocu_core::image::encode_png;
use ocu_core::{Client, Frame, Handler, Request, Response, Service, SessionInfo, Size, Viewer};

use protocol::{changed, encode, ClientMessage, Format, Keys};

/// Set once the view server is listening, for `start_session`'s answer.
static RUNNING: OnceLock<()> = OnceLock::new();

/// Where a session's live view is, when the view server runs and the
/// session's backend can be watched.
pub fn path_for(info: &SessionInfo) -> Option<String> {
    (RUNNING.get().is_some() && info.backend.starts_with("linux"))
        .then(|| format!("/sessions/{}/view", info.id))
}

/// Largest request head and body read.
const MAX_HEAD: usize = 16 << 10;
const MAX_BODY: usize = 1 << 20;

/// The view server's settings: `--view-listen` and `--view-token`, or
/// `OCU_VIEW_LISTEN` and `OCU_VIEW_TOKEN`.
#[derive(Debug, Default, PartialEq)]
pub struct ViewFlags {
    pub listen: Option<String>,
    pub token: Option<String>,
}

impl ViewFlags {
    pub fn parse(args: &[String]) -> Result<Self> {
        let mut flags = Self::default();
        let mut it = args.iter();
        while let Some(a) = it.next() {
            let (name, inline) = match a.split_once('=') {
                Some((n, v)) => (n, Some(v.to_string())),
                None => (a.as_str(), None),
            };
            let slot = match name {
                "--view-listen" => &mut flags.listen,
                "--view-token" => &mut flags.token,
                _ => continue,
            };
            let value = inline
                .or_else(|| it.next().cloned())
                .filter(|v| !v.is_empty() && !v.starts_with("--"))
                .ok_or_else(|| anyhow!("{name} takes a value"))?;
            *slot = Some(value);
        }
        let env = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty());
        flags.listen = flags.listen.or_else(|| env("OCU_VIEW_LISTEN"));
        flags.token = flags.token.or_else(|| env("OCU_VIEW_TOKEN"));
        Ok(flags)
    }

    /// The address to listen on and the token, when the server is wanted.
    pub fn resolve(self, fallback_token: Option<&str>) -> Result<Option<(SocketAddr, String)>> {
        let Some(listen) = self.listen else {
            return Ok(None);
        };
        let addr: SocketAddr = listen
            .parse()
            .map_err(|_| anyhow!("--view-listen takes an address and port, like 0.0.0.0:7900"))?;
        let token = self
            .token
            .or_else(|| fallback_token.map(str::to_string))
            .ok_or_else(|| {
                anyhow!("the view server needs a token: --view-token or OCU_VIEW_TOKEN")
            })?;
        check_token(&token)?;
        Ok(Some((addr, token)))
    }
}

/// Tokens are at least 16 characters a client can send in a header or a
/// query string unescaped.
pub fn check_token(token: &str) -> Result<()> {
    if token.len() < 16
        || !token
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-._~".contains(&b))
    {
        bail!("tokens are at least 16 letters, digits or -._~");
    }
    Ok(())
}

/// Compares without leaking where two strings first differ.
pub fn same(a: &str, b: &str) -> bool {
    a.len() == b.len() && a.bytes().zip(b.bytes()).fold(0u8, |d, (x, y)| d | (x ^ y)) == 0
}

type Job = Box<dyn FnOnce(&mut Client) + Send>;

struct Server {
    service: Arc<Service>,
    token: String,
    /// Starts and ends sessions, on a thread that outlives requests.
    worker: std::sync::Mutex<mpsc::Sender<Job>>,
}

impl Server {
    fn on_worker<R: Send + 'static>(
        &self,
        f: impl FnOnce(&mut Client) -> R + Send + 'static,
    ) -> Result<R> {
        let (tx, rx) = mpsc::channel();
        self.worker
            .lock()
            .unwrap()
            .send(Box::new(move |c| {
                let _ = tx.send(f(c));
            }))
            .map_err(|_| anyhow!("the view server's worker stopped"))?;
        rx.recv()
            .map_err(|_| anyhow!("the view server's worker stopped"))
    }
}

/// Starts the view server on `addr`, sharing `service`'s sessions with the
/// other clients (see [`Service::share_sessions`]).
pub fn start(service: Arc<Service>, addr: SocketAddr, token: String) -> Result<()> {
    let listener = TcpListener::bind(addr).with_context(|| format!("can't listen on {addr}"))?;
    service.share_sessions();
    let (tx, rx) = mpsc::channel::<Job>();
    let worker_service = service.clone();
    std::thread::Builder::new()
        .name("view-worker".into())
        .spawn(move || {
            let mut client = worker_service.client();
            while let Ok(job) = rx.recv() {
                job(&mut client);
            }
        })?;
    let server = Arc::new(Server {
        service,
        token,
        worker: std::sync::Mutex::new(tx),
    });
    std::thread::Builder::new()
        .name("view".into())
        .spawn(move || {
            for stream in listener.incoming().flatten() {
                let server = server.clone();
                let _ = std::thread::Builder::new()
                    .name("view-conn".into())
                    .spawn(move || {
                        if let Err(e) = connection(&server, stream) {
                            log::debug!("view connection: {e:#}");
                        }
                    });
            }
        })?;
    let _ = RUNNING.set(());
    log::warn!("live view listening on {addr}");
    Ok(())
}

/// One request, as much as a route needs.
struct Head {
    method: String,
    path: String,
    query: BTreeMap<String, String>,
    headers: BTreeMap<String, String>,
}

impl Head {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .get(&name.to_ascii_lowercase())
            .map(String::as_str)
    }
}

/// Reads a request's head, returning it and any bytes read past it.
fn read_head(stream: &mut TcpStream) -> Result<(Head, Vec<u8>)> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    let end = loop {
        let n = stream.read(&mut chunk)?;
        if n == 0 {
            bail!("closed before a request");
        }
        buf.extend_from_slice(&chunk[..n]);
        if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break i + 4;
        }
        if buf.len() > MAX_HEAD {
            bail!("request head too large");
        }
    };
    let mut headers = [httparse::EMPTY_HEADER; 64];
    let mut req = httparse::Request::new(&mut headers);
    req.parse(&buf[..end])?;
    let target = req.path.unwrap_or("/");
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    let head = Head {
        method: req.method.unwrap_or("GET").to_string(),
        path: path.to_string(),
        query: query
            .split('&')
            .filter_map(|kv| kv.split_once('=').or(Some((kv, ""))))
            .filter(|(k, _)| !k.is_empty())
            .map(|(k, v)| (k.to_string(), percent_decode(v)))
            .collect(),
        headers: req
            .headers
            .iter()
            .map(|h| {
                (
                    h.name.to_ascii_lowercase(),
                    String::from_utf8_lossy(h.value).into_owned(),
                )
            })
