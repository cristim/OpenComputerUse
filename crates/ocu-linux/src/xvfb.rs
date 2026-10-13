//! Sessions on a private X server (Xvfb) each: the app is started on it
//! through `DISPLAY`, so nothing it does touches the user's desktop. Input
//! goes in through XTEST and pictures come out of the server's framebuffer.
//!
//! Xvfb is looked for in `$OCU_XVFB`, next to this executable (a bundled
//! copy), in `../lib/opencomputeruse/`, then on `PATH`.

use std::collections::BTreeMap;
use std::io::Read as _;
use std::os::fd::FromRawFd as _;
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::sleep;
use std::time::{Duration, Instant};

use anyhow::{bail, Context as _, Result};
use x11rb::connection::Connection as _;
use x11rb::protocol::xproto::{
    self, AtomEnum, ConnectionExt as _, ImageFormat, InputFocus, MapState, Window,
};
use x11rb::protocol::xtest::ConnectionExt as _;
use x11rb::rust_connection::{DefaultStream, RustConnection};

use ocu_core::image::{encode_png, Order};
use ocu_core::keys::{parse_chord, parse_chords, Chord, Key, Modifiers, NamedKey};
use ocu_core::{
    pick_window, Action, Description, Frame, LaunchSpec, MouseButton, Rect, Screenshot, Session,
    Size, ViewInput, Viewer, WindowInfo,
};

use crate::{die_with_parent, hex, keys, random_bytes};

/// An Xauthority file with one cookie for any display, so only processes
/// given the file can connect to the session's server.
fn write_xauthority(path: &Path, cookie: &[u8]) -> Result<()> {
    fn field(out: &mut Vec<u8>, data: &[u8]) {
        out.extend_from_slice(&(data.len() as u16).to_be_bytes());
        out.extend_from_slice(data);
    }
    let mut out = Vec::new();
    out.extend_from_slice(&0xffffu16.to_be_bytes()); // FamilyWild
    field(&mut out, b"");
    field(&mut out, b""); // any display number
    field(&mut out, b"MIT-MAGIC-COOKIE-1");
    field(&mut out, cookie);
    use std::os::unix::fs::OpenOptionsExt as _;
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?;
    std::io::Write::write_all(&mut f, &out)?;
    Ok(())
}

struct Display {
    number: u32,
    server: Child,
    dir: PathBuf,
}

impl Display {
    fn start(xvfb: &Path, size: Size) -> Result<(Self, Vec<u8>)> {
        let dir = std::env::temp_dir().join(format!(
            "ocu-{}-{}",
            std::process::id(),
            hex(&random_bytes(4)?)
        ));
        std::fs::create_dir(&dir)?;
        let cookie = random_bytes(16)?;
        let auth = dir.join("Xauthority");
        write_xauthority(&auth, &cookie)?;

        // Xvfb picks a free display itself and writes its number to the fd.
        let mut fds = [0; 2];
        if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
            bail!("pipe: {}", std::io::Error::last_os_error());
        }
        let (read_fd, write_fd) = (fds[0], fds[1]);
        let mut cmd = Command::new(xvfb);
        cmd.arg("-displayfd")
            .arg(write_fd.to_string())
            .arg("-screen")
            .arg("0")
            .arg(format!("{}x{}x24", size.width, size.height))
            .args(["-nolisten", "tcp", "-noreset", "-auth"])
            .arg(&auth)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        die_with_parent(&mut cmd);
        let spawned = cmd.spawn();
        unsafe { libc::close(write_fd) };
        let mut server = match spawned {
            Ok(c) => c,
            Err(e) => {
                unsafe { libc::close(read_fd) };
                return Err(e).context("starting Xvfb");
            }
        };
        let mut pipe = unsafe { std::fs::File::from_raw_fd(read_fd) };
        let mut out = String::new();
        // Xvfb closes the pipe once the number is written (or on failure).
        let read = pipe.read_to_string(&mut out);
        let number: u32 = match read.ok().and_then(|_| out.trim().parse().ok()) {
            Some(n) => n,
            None => {
                let _ = server.kill();
                bail!("Xvfb did not start (it reported \"{}\")", out.trim());
            }
        };
        Ok((
            Self {
                number,
                server,
                dir,
            },
            cookie,
        ))
    }

    fn name(&self) -> String {
        format!(":{}", self.number)
    }

    fn auth_file(&self) -> PathBuf {
        self.dir.join("Xauthority")
    }
}

impl Drop for Display {
    fn drop(&mut self) {
        let _ = self.server.kill();
        let _ = self.server.wait();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn connect(number: u32, cookie: &[u8]) -> Result<(RustConnection, Window)> {
    let path = format!("/tmp/.X11-unix/X{number}");
    let deadline = Instant::now() + Duration::from_secs(10);
    let unix = loop {
        match std::os::unix::net::UnixStream::connect(&path) {
            Ok(s) => break s,
            Err(_) if Instant::now() < deadline => sleep(Duration::from_millis(50)),
            Err(e) => return Err(e).with_context(|| format!("connecting to {path}")),
        }
    };
    let (stream, _) = DefaultStream::from_unix_stream(unix)?;
    let conn = RustConnection::connect_to_stream_with_auth_info(
        stream,
        0,
        b"MIT-MAGIC-COOKIE-1".to_vec(),
        cookie.to_vec(),
    )
    .context("X handshake")?;
    let root = conn.setup().roots[0].root;
    conn.xtest_get_version(2, 2)?
        .reply()
        .context("the X server has no XTEST")?;
    Ok((conn, root))
}

/// The keymap, shared by the session and its viewer: both lend spare
/// keycodes to characters the layout lacks.
type SharedKeymap = Arc<Mutex<keys::Keymap>>;

pub struct LinuxSession {
    app: Child,
    name: String,
    conn: RustConnection,
    root: Window,
    keymap: SharedKeymap,
    cookie: Vec<u8>,
    /// The session's private bus and the file chooser portal on it. Dropping
    /// the bus ends its dbus-daemon, and with it the portal's bridge.
    portal: crate::Portal,
