//! `opencomputeruse ssh-setup HOST --name NAME`: installs this version
//! on a Linux host over SSH, has it serve on that host's loopback only,
//! makes a device key there, and keeps an SSH tunnel to it up from this
//! computer. With `--use-installed` it instead connects to an
//! opencomputeruse already running there (Linux or macOS) and changes
//! nothing on the host but the new device. The hosts file then holds a plain `http://127.0.0.1:PORT` URL,
//! so the generic skill needs nothing new.
//!
//! The builders are pure; `setup` is the runner. Host, name and key path are
//! validated first, ssh gets them as separate arguments after `--`, and the
//! remote script is a constant that reaches the host on stdin (its few
//! values are validated, then quoted).

use std::collections::HashSet;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use anyhow::{bail, ensure, Context as _, Result};

use super::skill;

/// The port the remote server listens on, on its loopback.
const REMOTE_PORT: u16 = 8642;
/// The first local port tried for a tunnel.
const FIRST_LOCAL_PORT: u16 = 18642;
const UNIT_PREFIX: &str = "ocu-tunnel-";
const LABEL_PREFIX: &str = "com.infrawrench.opencomputeruse.tunnel.";
const RELEASES_DOWNLOAD: &str = "https://github.com/IAmJSD/OpenComputerUse/releases/download";

// ------------------------------------------------------------ validation

fn plain(s: &str) -> bool {
    !s.is_empty()
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
        && !s.starts_with('-')
}

/// An SSH alias or `user@host`, with plain parts that cannot be SSH options.
pub fn validate_host(host: &str) -> Result<()> {
    let ok = host
        .split_once('@')
        .map_or_else(|| plain(host), |(user, host)| plain(user) && plain(host));
    ensure!(
        ok,
        "\"{host}\" is not an SSH alias or user@host (letters, digits and . _ - only, no leading dash)"
    );
    Ok(())
}

/// The name of the host in the hosts file and of the tunnel and device made
/// for it.
pub fn validate_name(name: &str) -> Result<()> {
    ensure!(
        plain(name) && !name.starts_with('.') && name.len() <= 40,
        "\"{name}\" is not a usable name (letters, digits and . _ -, up to 40, no leading dot or dash)"
    );
    Ok(())
}

/// A key or program path that is safe to put in a unit file, a plist and an
/// ssh argument: absolute, with no spaces, `%`, `$`, quotes, backslashes,
/// angle brackets, `&` or control characters.
pub fn validate_path(path: &str) -> Result<()> {
    let bad = |c: char| {
        c.is_whitespace()
            || c.is_control()
            || matches!(c, '%' | '$' | '"' | '\'' | '`' | '\\' | '<' | '>' | '&')
    };
    ensure!(
        path.starts_with('/') && !path.chars().any(bad),
        "\"{path}\" must be an absolute path without spaces, %, $, quotes or backslashes"
    );
    Ok(())
}

/// What a remote host reports for `uname -sm`. Installing needs a release
/// binary, so only Linux on x86_64 or aarch64; connecting to an install that
/// is already there (`connect`) also takes macOS.
pub fn parse_probe(out: &str, connect: bool) -> Result<String> {
    let out = last_line(out);
    let mut it = out.split_whitespace();
    let (os, arch) = (it.next().unwrap_or_default(), it.next().unwrap_or_default());
    match (os, arch) {
        ("Linux", "x86_64" | "amd64" | "aarch64" | "arm64") => Ok(format!("{os} {arch}")),
        ("Linux" | "Darwin", _) if connect && !arch.is_empty() => Ok(format!("{os} {arch}")),
        ("Darwin", _) => bail!(
            "macOS remotes are not installed over ssh yet; with opencomputeruse already there, use --use-installed"
        ),
        _ if connect => bail!(
            "unsupported remote \"{}\"; --use-installed needs Linux or macOS",
            out.trim()
        ),
        _ => bail!(
            "unsupported remote \"{}\"; only Linux x86_64 and aarch64 have a release",
            out.trim()
        ),
    }
}

/// The remote opencomputeruse path the check script reports: absolute, one
/// line. It is not `validate_path`d: `$HOME` may hold spaces. It only ever
/// reaches the remote as a quoted value.
pub fn validate_remote_bin(path: &str) -> Result<()> {
    ensure!(
        path.starts_with('/') && !path.chars().any(char::is_control),
        "the remote reported \"{}\" as opencomputeruse, which is not an absolute path",
        path.escape_debug()
    );
    Ok(())
}

/// The last non-empty line: login banners come before a command's output.
fn last_line(s: &str) -> &str {
    s.lines()
        .rev()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or_default()
}

// ------------------------------------------------------------ ssh argv

#[derive(Debug, Clone)]
pub struct Target {
    host: String,
    key: Option<String>,
}

impl Target {
    pub fn new(host: &str, key: Option<&str>) -> Result<Self> {
        validate_host(host)?;
        if let Some(k) = key {
            validate_path(k)?;
        }
        Ok(Self {
            host: host.into(),
            key: key.map(Into::into),
        })
    }

    fn key_opts(&self) -> Vec<String> {
        match &self.key {
            Some(k) => vec![
                "-o".into(),
                "IdentitiesOnly=yes".into(),
                "-i".into(),
                k.clone(),
            ],
            None => Vec::new(),
        }
    }
}

/// Whether ssh may ask the user anything. The first connection is
/// interactive so the host key can be accepted into known_hosts; every
/// later one must work unattended, as the tunnel will.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Mode {
    Interactive,
    Batch,
}

/// Arguments for `ssh` to run `remote` (words) on the target.
pub fn ssh_args(t: &Target, mode: Mode, remote: &[&str]) -> Vec<String> {
    let mut a: Vec<String> = vec!["-o".into(), "ConnectTimeout=15".into()];
    if mode == Mode::Batch {
        a.extend(["-o", "BatchMode=yes", "-o", "StrictHostKeyChecking=yes"].map(String::from));
    }
    a.extend(t.key_opts());
    a.push("--".into());
    a.push(t.host.clone());
    a.extend(remote.iter().map(|s| s.to_string()));
    a
}

/// Arguments for the long-running tunnel from `127.0.0.1:local` to the
/// remote loopback server. Never asks, never accepts an unknown host key.
pub fn tunnel_args(t: &Target, local: u16, remote_port: u16) -> Vec<String> {
    let mut a: Vec<String> = [
        "-N",
        "-L",
        &format!("127.0.0.1:{local}:127.0.0.1:{remote_port}"),
        "-o",
        "BatchMode=yes",
        "-o",
        "ExitOnForwardFailure=yes",
        "-o",
        "ServerAliveInterval=30",
        "-o",
        "ServerAliveCountMax=3",
        "-o",
        "StrictHostKeyChecking=yes",
    ]
    .map(String::from)
    .to_vec();
    a.extend(t.key_opts());
    a.push("--".into());
    a.push(t.host.clone());
    a
}

// ------------------------------------------------------- remote script

/// `bin` is the remote opencomputeruse the check found; `None` is the one
/// the install put in `~/.local/bin`.
pub enum RemoteJob<'a> {
    Install {
        version: &'a str,
        port: u16,
    },
    Check {
        port: u16,
    },
    /// `replace` gives a device of the same name a new key; without it a
    /// taken name fails.
    DeviceAdd {
        bin: Option<&'a str>,
        name: &'a str,
        url: &'a str,
        replace: bool,
    },
    DeviceRemove {
        bin: Option<&'a str>,
        name: &'a str,
    },
}

/// `s` as one shell word.
fn sh_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

/// The awk program that turns /proc/net/tcp{,6} lines into `addr:port`
/// for listeners on the port: loopback (v4 and v4-mapped) as 127.0.0.1, v6
/// loopback as `[::1]` (a tunnel to 127.0.0.1 cannot reach it), all-zero as
/// 0.0.0.0, anything else as `other`.
macro_rules! proc_awk {
    () => {
        r#"
      $4 == "0A" {
        split($2, a, ":")
        if (a[2] != hex) next
        ip = a[1]
        if (ip == "0100007F" || ip == "0000000000000000FFFF00000100007F") print "127.0.0.1:" port
        else if (ip == "00000000000000000000000001000000") print "[::1]:" port
        else if (ip ~ /^0+$/) print "0.0.0.0:" port
        else print "other:" port
      }"#
    };
}

/// The shell function `listeners`, which prints the `addr:port` of every
/// listener, from ss or /proc/net/tcp; it fails with neither. `$OCU_PORT`
/// must be set.
macro_rules! listeners_fn {
    () => {
        concat!(
            r#"listeners() {
  if command -v ss >/dev/null 2>&1; then
    ss -ltn | awk 'NR > 1 { print $4 }'
  elif [ -r /proc/net/tcp ]; then
    hex=$(printf '%04X' "$OCU_PORT")
    cat /proc/net/tcp /proc/net/tcp6 2>/dev/null | awk -v hex="$hex" -v port="$OCU_PORT" '"#,
            proc_awk!(),
            r#"'
  else
    return 1
  fi
}
"#
        )
    };
}

/// `device list` is the probe: releases before the device commands fail it
/// as an unknown command.
macro_rules! device_cli_fn {
    () => {
        r#"require_device_cli() {
  "$1" device list >/dev/null 2>&1 || fail "remote opencomputeruse is too old, update it"
}
"#
    };
}

const INSTALL_BODY: &str = concat!(
    r#"set -eu
fail() { echo "ocu-setup: $*" >&2; exit 1; }
"#,
    device_cli_fn!(),
    r#"
[ "$(uname -s)" = Linux ] || fail "only Linux remotes are supported"
case "$(uname -m)" in
  x86_64|amd64) arch=x86_64 ;;
  aarch64|arm64) arch=aarch64 ;;
  *) fail "no release binary for $(uname -m)" ;;
esac
if command -v curl >/dev/null 2>&1; then
  fetch() { curl -fsSL --retry 3 -o "$1" "$2"; }
elif command -v wget >/dev/null 2>&1; then
  fetch() { wget -q -O "$1" "$2"; }
else
  fail "curl or wget is needed to download opencomputeruse"
fi
bin="$HOME/.local/bin/opencomputeruse"
mkdir -p "$HOME/.local/bin"
if [ "$("$bin" --version 2>/dev/null || true)" != "opencomputeruse $OCU_VERSION" ]; then
  tmp="$bin.new.$$"
  fetch "$tmp" "$OCU_RELEASES/v$OCU_VERSION/opencomputeruse-linux-$arch" \
