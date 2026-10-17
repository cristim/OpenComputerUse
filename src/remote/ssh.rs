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
    || { rm -f "$tmp"; fail "could not download release v$OCU_VERSION for $arch"; }
  chmod 755 "$tmp"
  "$tmp" --version >/dev/null || fail "the downloaded binary does not run here"
  require_device_cli "$tmp"
  mv -f "$tmp" "$bin"
fi
"$bin" --version >/dev/null || fail "the downloaded binary does not run here"
require_device_cli "$bin"

export XDG_RUNTIME_DIR="${XDG_RUNTIME_DIR:-/run/user/$(id -u)}"
systemctl --user show-environment >/dev/null 2>&1 \
  || fail "no systemd user manager for $(id -un) (is this a login session?)"
loginctl enable-linger "$(id -un)" 2>/dev/null \
  || echo "ocu-setup: warning: could not enable linger; the server stops at logout and starts only at login" >&2

"$bin" serve --install --port "$OCU_PORT" --listen-on 127.0.0.1

"#,
    listeners_fn!(),
    r#"i=0
while :; do
  out=$(listeners) || fail "need ss or /proc/net/tcp to check what the server listens on"
  printf '%s\n' "$out" | grep -qx "127.0.0.1:$OCU_PORT" && break
  i=$((i + 1))
  [ "$i" -lt 10 ] || fail "the server is not listening on 127.0.0.1:$OCU_PORT"
  sleep 1
done
bad=$(printf '%s\n' "$out" | grep -E ":$OCU_PORT\$" | grep -vx "127.0.0.1:$OCU_PORT" || true)
[ -z "$bad" ] || fail "the server also listens on $bad; refusing to leave it exposed"
echo "ocu-setup: serving on 127.0.0.1:$OCU_PORT" >&2
"#
);

/// Finds an existing install and checks that it serves on `$OCU_PORT` where a
/// tunnel to 127.0.0.1 gets through. Changes nothing on the host. stdout is
/// the binary's path; the version and warnings go to stderr.
const CHECK_BODY: &str = concat!(
    r#"set -eu
fail() { echo "ocu-setup: $*" >&2; exit 1; }
"#,
    device_cli_fn!(),
    r#"
bin=
c=$(command -v opencomputeruse 2>/dev/null || true)
case "$c" in /*) [ -x "$c" ] && bin=$c ;; esac
for c in /Applications/OpenComputerUse.app/Contents/MacOS/opencomputeruse \
  "$HOME/Applications/OpenComputerUse.app/Contents/MacOS/opencomputeruse" \
  "$HOME/.local/bin/opencomputeruse"; do
  if [ -z "$bin" ] && [ -x "$c" ]; then bin=$c; fi
done
[ -n "$bin" ] || fail "opencomputeruse is not installed on this host (looked on PATH, in /Applications, ~/Applications and ~/.local/bin); install it there, or run without --use-installed"
ver=$("$bin" --version 2>/dev/null) || fail "$bin does not run here"
require_device_cli "$bin"
echo "ocu-version: $ver" >&2

"#,
    listeners_fn!(),
    r#"
if [ "$(uname -s)" = Darwin ]; then
  command -v lsof >/dev/null 2>&1 || fail "need lsof to check what the server listens on"
  out=$(lsof -nP -iTCP:"$OCU_PORT" -sTCP:LISTEN -Fn | sed -n 's/^n//p')
  none="cannot verify that anything listens on port $OCU_PORT (lsof shows only this user's processes); turn the HTTP server on first if it is off"
else
  out=$(listeners) || fail "need ss or /proc/net/tcp to check what the server listens on"
  none="nothing listens on port $OCU_PORT; turn the HTTP server on first"
fi
mine=$(printf '%s\n' "$out" | grep -E ":$OCU_PORT\$" || true)
[ -n "$mine" ] || fail "$none"
reach=$(printf '%s\n' "$mine" | grep -xE '(127\.0\.0\.1|0\.0\.0\.0|\*|\[::\]|\[::ffff:127\.0\.0\.1\]|\[::ffff:0\.0\.0\.0\]):'"$OCU_PORT" || true)
[ -n "$reach" ] || fail "the server listens only on $(printf '%s' "$mine" | tr '\n' ' '), which a tunnel to 127.0.0.1 cannot reach; set listen_on to 127.0.0.1 or all"
open=$(printf '%s\n' "$mine" | grep -vxE '(127\.0\.0\.1|\[::1\]|\[::ffff:127\.0\.0\.1\]):'"$OCU_PORT" || true)
[ -z "$open" ] || echo "ocu-setup: warning: the server also listens on $(printf '%s' "$open" | tr '\n' ' '), not just loopback; limit it with listen_on if that is unintended" >&2
printf '%s\n' "$bin"
"#
);

const DEVICE_ADD_BODY: &str = r#"set -eu
exec "${OCU_BIN:-$HOME/.local/bin/opencomputeruse}" device add --name "$OCU_NAME" --url "$OCU_URL" ${OCU_REPLACE:+--replace}
"#;

const DEVICE_REMOVE_BODY: &str = r#"set -eu
exec "${OCU_BIN:-$HOME/.local/bin/opencomputeruse}" device remove --name "$OCU_NAME"
"#;

/// The script to feed `sh -s` on the remote: a few quoted assignments, then
/// a body that is the same every time.
pub fn remote_script(job: &RemoteJob) -> Result<String> {
    let mut s = String::new();
    let mut set = |k: &str, v: &str| s.push_str(&format!("{k}={}\n", sh_quote(v)));
    let body = match job {
        RemoteJob::Install { version, port } => {
            ensure!(
                !version.is_empty()
                    && version
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '+' | '-')),
                "odd version \"{version}\""
            );
            set("OCU_VERSION", version);
            set("OCU_PORT", &port.to_string());
            set("OCU_RELEASES", RELEASES_DOWNLOAD);
            INSTALL_BODY
        }
        RemoteJob::Check { port } => {
            set("OCU_PORT", &port.to_string());
            CHECK_BODY
        }
        RemoteJob::DeviceAdd {
            bin,
            name,
            url,
            replace,
        } => {
            validate_name(name)?;
            ensure!(
                url.starts_with("http://127.0.0.1:")
                    && url
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || matches!(c, ':' | '/' | '.')),
                "odd url \"{url}\""
            );
            if let Some(b) = bin {
                validate_remote_bin(b)?;
                set("OCU_BIN", b);
            }
            set("OCU_NAME", name);
            set("OCU_URL", url);
            set("OCU_REPLACE", if *replace { "1" } else { "" });
            DEVICE_ADD_BODY
        }
        RemoteJob::DeviceRemove { bin, name } => {
            validate_name(name)?;
            if let Some(b) = bin {
                validate_remote_bin(b)?;
                set("OCU_BIN", b);
            }
            set("OCU_NAME", name);
            DEVICE_REMOVE_BODY
        }
    };
    s.push_str(body);
    Ok(s)
}

// -------------------------------------------------------------- tunnel

/// systemd's quoting for one `ExecStart=` word.
pub fn systemd_quote(s: &str) -> String {
    let body = s
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('%', "%%")
        .replace('$', "$$");
    format!("\"{body}\"")
}

pub fn unit_file_name(name: &str) -> String {
    format!("{UNIT_PREFIX}{name}.service")
}

pub fn launchd_label(name: &str) -> String {
    format!("{LABEL_PREFIX}{name}")
}

/// A systemd user unit that keeps the tunnel up, retrying forever.
pub fn tunnel_unit(name: &str, host: &str, ssh: &str, args: &[String]) -> Result<String> {
    validate_name(name)?;
    validate_path(ssh)?;
    let exec: Vec<String> = std::iter::once(ssh)
        .chain(args.iter().map(String::as_str))
        .map(systemd_quote)
        .collect();
    Ok(format!(
        "[Unit]\nDescription=OpenComputerUse SSH tunnel to {host} ({name})\nStartLimitIntervalSec=0\n\n[Service]\nExecStart={}\nRestart=always\nRestartSec=5\n\n[Install]\nWantedBy=default.target\n",
        exec.join(" ")
    ))
}

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// A LaunchAgent that keeps the tunnel up from login on.
pub fn tunnel_plist(name: &str, ssh: &str, args: &[String]) -> Result<String> {
    validate_name(name)?;
    validate_path(ssh)?;
    let words: String = std::iter::once(ssh)
        .chain(args.iter().map(String::as_str))
        .map(|w| format!("\t\t<string>{}</string>\n", xml_escape(w)))
        .collect();
    Ok(format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
	<key>Label</key>
	<string>{}</string>
	<key>ProgramArguments</key>
	<array>
{words}	</array>
	<key>RunAtLoad</key>
	<true/>
	<key>KeepAlive</key>
	<true/>
	<key>ThrottleInterval</key>
	<integer>10</integer>
</dict>
</plist>
"#,
        xml_escape(&launchd_label(name))
    ))
}

/// The local port a tunnel unit or plist forwards from.
pub fn tunnel_port(text: &str) -> Option<u16> {
    let head = &text[..text.find(":127.0.0.1:")?];
    let digits: String = head
        .chars()
        .rev()
        .take_while(char::is_ascii_digit)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    digits.parse().ok()
}

/// The tunnels already set up in `dir`, as (name, local port), from files
/// named `prefix` + name + `suffix`.
fn existing_tunnels(dir: &Path, prefix: &str, suffix: &str) -> Vec<(String, u16)> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter_map(|e| {
            let file = e.file_name().to_string_lossy().into_owned();
            let name = file.strip_prefix(prefix)?.strip_suffix(suffix)?.to_string();
            let port = tunnel_port(&std::fs::read_to_string(e.path()).ok()?)?;
            Some((name, port))
        })
        .collect()
}

/// The local port for `name`'s tunnel: the one its unit already forwards
/// from, else the first free one from 18642 that no other tunnel uses.
pub fn pick_port(
    name: &str,
    existing: &[(String, u16)],
    is_free: impl Fn(u16) -> bool,
) -> Result<u16> {
    if let Some((_, port)) = existing.iter().find(|(n, _)| n == name) {
        return Ok(*port);
    }
    let taken: HashSet<u16> = existing.iter().map(|(_, p)| *p).collect();
    (FIRST_LOCAL_PORT..FIRST_LOCAL_PORT + 200)
        .find(|p| !taken.contains(p) && is_free(*p))
        .context("no free local port from 18642 up")
}

// -------------------------------------------------------------- runner

/// What a setup needs, from `ssh-setup`'s arguments or the app's form.
#[derive(Debug, Clone)]
pub struct Options {
    pub host: String,
    pub name: String,
    pub key: Option<String>,
    /// Connect to an opencomputeruse already on the remote instead of
    /// installing one.
    pub use_installed: bool,
    pub remote_port: u16,
    /// Give a remote device of the same name a new key.
    pub replace: bool,
}

impl Options {
    /// Checks the values, with a leading `~/` in the key path expanded.
    pub fn new(
        host: &str,
        name: &str,
        key: Option<&str>,
        use_installed: bool,
        remote_port: Option<u16>,
        replace: bool,
    ) -> Result<Self> {
        ensure!(
            use_installed || remote_port.is_none(),
            "--remote-port only goes with --use-installed"
        );
        let key = key.map(|k| match k.strip_prefix("~/") {
            Some(rest) => crate::clients::home()
                .join(rest)
                .to_string_lossy()
                .into_owned(),
            None => k.to_string(),
        });
        validate_host(host)?;
        validate_name(name)?;
        if let Some(k) = &key {
            validate_path(k)?;
            ensure!(Path::new(k).is_file(), "no key file at {k}");
        }
        Ok(Self {
            host: host.into(),
            name: name.into(),
            key,
            use_installed,
            remote_port: remote_port.unwrap_or(REMOTE_PORT),
            replace,
        })
    }
}

fn parse_args(args: &[String]) -> Result<Options> {
    let (mut host, mut name, mut key, mut remote_port) = (None, None, None, None);
    let (mut use_installed, mut replace) = (false, false);
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--name" => name = it.next().cloned(),
            "-i" | "--identity" => key = it.next().cloned(),
            "--use-installed" => use_installed = true,
            "--replace" => replace = true,
            "--remote-port" => {
                let v = it.next().map(String::as_str).unwrap_or_default();
                remote_port = Some(
                    v.parse::<u16>()
                        .ok()
                        .filter(|p| *p != 0)
                        .with_context(|| format!("--remote-port takes 1 to 65535, not \"{v}\""))?,
                );
            }
            _ if a.starts_with('-') => bail!("unknown option \"{a}\" for ssh-setup"),
            _ if host.is_none() => host = Some(a.clone()),
            _ => bail!("unexpected \"{a}\""),
        }
    }
    let usage = "usage: opencomputeruse ssh-setup HOST --name NAME [-i KEYFILE] [--replace] [--use-installed [--remote-port P]] (HOST is an SSH alias or user@host)";
    let (host, name) = (host.context(usage)?, name.context(usage)?);
    Options::new(
        &host,
        &name,
        key.as_deref(),
        use_installed,
        remote_port,
        replace,
    )
}

/// What the remote check reported.
#[derive(Debug, PartialEq)]
struct Checked {
    bin: String,
    warnings: Vec<String>,
}

/// Reads the check script's output: the binary on the last stdout line, its
/// version and the script's warnings on stderr. A different version from
/// `local_version` is a warning, not an error.
fn parse_check(stdout: &str, stderr: &str, local_version: &str) -> Result<Checked> {
    let bin = last_line(stdout);
    validate_remote_bin(bin)?;
    let mut warnings: Vec<String> = stderr
        .lines()
        .filter_map(|l| l.strip_prefix("ocu-setup: warning: "))
        .map(String::from)
        .collect();
    let remote = stderr
        .lines()
        .find_map(|l| l.strip_prefix("ocu-version: opencomputeruse "))
        .map(str::trim);
    match remote {
        Some(v) if v == local_version => {}
        Some(v) => warnings.push(format!(
            "the remote runs opencomputeruse {v}, this computer {local_version}; they may not match"
        )),
        None => warnings.push("the remote did not report its version".into()),
    }
    Ok(Checked {
        bin: bin.into(),
        warnings,
    })
}

/// The first `ssh` on PATH, which must be a path that is safe in a unit or
/// plist; with none on PATH, `/usr/bin/ssh`.
fn ssh_from_path(path: &std::ffi::OsStr) -> Result<String> {
    let Some(found) = std::env::split_paths(path)
        .filter(|d| d.is_absolute())
        .map(|d| d.join("ssh"))
        .find(|p| p.is_file())
    else {
        return Ok("/usr/bin/ssh".into());
    };
    let found = found.to_string_lossy().into_owned();
    validate_path(&found).with_context(|| format!("the ssh on PATH, {found}, cannot be used"))?;
    Ok(found)
}

fn find_ssh() -> Result<String> {
    ssh_from_path(&std::env::var_os("PATH").unwrap_or_default())
}

struct Out {
    stdout: String,
    stderr: String,
}

fn run_checked(
    argv: &[String],
    script: Option<&str>,
    tty: bool,
    capture_stderr: bool,
    what: &str,
) -> Result<Out> {
    let (ok, out) = run_ssh_status(argv, script, tty, capture_stderr)?;
    ensure!(ok, "{what} failed{}", detail(&out.stderr));
    Ok(out)
}

/// ": " and ssh's complaint, if it made one.
fn detail(stderr: &str) -> String {
    match stderr.trim() {
        "" => String::new(),
        e => format!(": {e}"),
    }
}

/// Runs ssh with `script` on stdin if given. stdout is captured. With a
/// terminal (`tty`) stderr is captured only when asked, else passed through,
/// and without a script ssh may read the terminal; without one, stderr is
/// always captured and there is nothing to read.
fn run_ssh_status(
    argv: &[String],
    script: Option<&str>,
    tty: bool,
    capture_stderr: bool,
) -> Result<(bool, Out)> {
    let mut cmd = Command::new(find_ssh()?);
    cmd.args(argv)
        .stdin(match (script, tty) {
            (Some(_), _) => Stdio::piped(),
            (None, true) => Stdio::inherit(),
            (None, false) => Stdio::null(),
        })
        .stdout(Stdio::piped())
        .stderr(if capture_stderr || !tty {
            Stdio::piped()
        } else {
            Stdio::inherit()
        });
    let mut child = cmd.spawn().context("running ssh")?;
    // ssh may exit before reading the script; its stderr says why.
    let written = match script {
        Some(script) => child
            .stdin
            .take()
            .context("no stdin for ssh")?
            .write_all(script.as_bytes()),
        None => Ok(()),
    };
    let out = child.wait_with_output()?;
    if let Err(e) = written {
        ensure!(
            e.kind() == std::io::ErrorKind::BrokenPipe,
            "writing to ssh: {e}"
        );
    }
    Ok((
        out.status.success(),
        Out {
            stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
        },
    ))
}

fn uid() -> u32 {
    #[cfg(unix)]
    return unsafe { libc::getuid() };
    #[cfg(not(unix))]
    0
}

fn unit_dir() -> PathBuf {
    if cfg!(target_os = "macos") {
        crate::clients::home().join("Library/LaunchAgents")
    } else {
        std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| crate::clients::home().join(".config"))
            .join("systemd/user")
    }
}

fn tunnel_file(name: &str) -> PathBuf {
    if cfg!(target_os = "macos") {
        unit_dir().join(format!("{}.plist", launchd_label(name)))
    } else {
        unit_dir().join(unit_file_name(name))
    }
}

fn run(program: &str, a: &[&str]) -> Result<bool> {
    Ok(Command::new(program)
        .args(a)
        .status()
        .with_context(|| format!("running {program}"))?
        .success())
}

/// Loads the unit or plist at `tunnel_file(name)` and (re)starts it; it then
/// restarts on its own whenever ssh exits.
fn start_tunnel(name: &str) -> Result<()> {
    let path = tunnel_file(name);
    if cfg!(target_os = "macos") {
        let domain = format!("gui/{}", uid());
        let _ = run(
            "launchctl",
            &["bootout", &format!("{domain}/{}", launchd_label(name))],
        );
        // bootout returns before the label is gone, and bootstrap then fails.
        for attempt in 0..10 {
            if run(
                "launchctl",
                &["bootstrap", &domain, &path.to_string_lossy()],
            )? {
                return Ok(());
            }
            if attempt < 9 {
                std::thread::sleep(Duration::from_millis(500));
            }
        }
        bail!("launchctl bootstrap failed");
    }
    let unit = unit_file_name(name);
    ensure!(
        run("systemctl", &["--user", "daemon-reload"])?,
        "systemctl --user daemon-reload failed"
    );
    ensure!(
        run("systemctl", &["--user", "enable", &unit])?,
        "systemctl --user enable failed"
    );
    ensure!(
        run("systemctl", &["--user", "restart", &unit])?,
        "systemctl --user restart failed"
    );
    Ok(())
}

/// Stops the tunnel and deletes its unit or plist; best effort.
fn remove_tunnel(name: &str) {
    if cfg!(target_os = "macos") {
        let domain = format!("gui/{}", uid());
        let _ = run(
            "launchctl",
            &["bootout", &format!("{domain}/{}", launchd_label(name))],
        );
    } else {
        let _ = run(
            "systemctl",
            &["--user", "disable", "--now", &unit_file_name(name)],
        );
    }
    let _ = std::fs::remove_file(tunnel_file(name));
    if !cfg!(target_os = "macos") {
        let _ = run("systemctl", &["--user", "daemon-reload"]);
    }
}

fn install_tunnel(t: &Target, name: &str, local: u16, remote_port: u16) -> Result<()> {
    let ssh = find_ssh()?;
    let args = tunnel_args(t, local, remote_port);
    std::fs::create_dir_all(unit_dir())?;
    let text = if cfg!(target_os = "macos") {
        tunnel_plist(name, &ssh, &args)?
    } else {
        tunnel_unit(name, &t.host, &ssh, &args)?
    };
    std::fs::write(tunnel_file(name), text)?;
    start_tunnel(name)
}

/// After a failed setup: a tunnel made for this run goes away; one that was
/// replaced gets its old file and a restart.
fn undo_tunnel(name: &str, previous: Option<&str>) {
    match previous {
        None => remove_tunnel(name),
        Some(text) => {
            if std::fs::write(tunnel_file(name), text).is_err() || start_tunnel(name).is_err() {
                eprintln!(
                    "Could not restore the previous tunnel \"{name}\"; check {}",
                    tunnel_file(name).display()
                );
            }
        }
    }
}

/// Takes the lock that keeps two setups from picking the same port; held
/// until the process exits.
#[cfg(unix)]
fn lock_setup() -> Result<std::fs::File> {
    use std::os::fd::AsRawFd as _;
    let dir = crate::config::config_dir();
    std::fs::create_dir_all(&dir)?;
    let file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join("ssh-setup.lock"))?;
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        let e = std::io::Error::last_os_error();
        if e.kind() == std::io::ErrorKind::WouldBlock {
            bail!("another ssh-setup is running");
        }
        return Err(e).context("locking ssh-setup.lock");
    }
    Ok(file)
}

#[cfg(not(unix))]
fn lock_setup() -> Result<std::fs::File> {
    bail!("ssh-setup needs macOS or Linux on this computer")
}

/// Whether every process listening, in `lsof -F c` (macOS) or `ss -ltnp`
/// (Linux) output, is ssh.
pub fn listeners_are_ssh(out: &str) -> bool {
    let names: Vec<&str> = if out.lines().any(|l| l.starts_with('c')) && !out.contains("users:") {
        out.lines().filter_map(|l| l.strip_prefix('c')).collect()
    } else {
        out.split("(\"")
            .skip(1)
            .filter_map(|r| r.split('"').next())
            .collect()
    };
    !names.is_empty() && names.iter().all(|n| *n == "ssh")
}

/// Refuses to go on unless an ssh process is what listens on the port, so
/// the key never goes to anything else.
fn verify_listener_is_ssh(local: u16) -> Result<()> {
    let (program, args): (&str, Vec<String>) = if cfg!(target_os = "macos") {
        (
            "lsof",
            vec![
                "-nP".into(),
                format!("-iTCP:{local}"),
                "-sTCP:LISTEN".into(),
                "-Fc".into(),
            ],
        )
    } else {
        ("ss", vec!["-ltnp".into(), format!("sport = :{local}")])
    };
    let out = Command::new(program)
        .args(&args)
        .output()
        .with_context(|| format!("running {program} to check who listens on 127.0.0.1:{local}"))?;
    let text = String::from_utf8_lossy(&out.stdout);
    ensure!(
        listeners_are_ssh(&text),
        "could not confirm that ssh is what listens on 127.0.0.1:{local}; not sending the key"
    );
    Ok(())
}

/// Asks the server through the tunnel with the new key, retrying while the
/// tunnel comes up or the remote server finishes starting.
fn check_tunnel(local: u16, key: &str) -> Result<()> {
    let mut verified = false;
    for _ in 0..20 {
        if verify_listener_is_ssh(local).is_ok() {
            verified = true;
            break;
        }
        std::thread::sleep(Duration::from_secs(1));
    }
    if !verified {
        verify_listener_is_ssh(local)?;
    }
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .proxy(None)
        .timeout_global(Some(Duration::from_secs(5)))
        .build()
        .into();
    let mut last = String::new();
    for _ in 0..20 {
        match agent
            .get(&format!("http://127.0.0.1:{local}/v1/tools"))
            .header("Authorization", &format!("Bearer {key}"))
            .call()
        {
            Ok(_) => return Ok(()),
            Err(ureq::Error::StatusCode(c @ (401 | 403))) => {
                bail!("the server through the tunnel rejected the new key ({c})")
            }
            Err(e) => last = e.to_string(),
        }
        std::thread::sleep(Duration::from_secs(1));
    }
    bail!("the server did not answer through the tunnel on 127.0.0.1:{local}: {last}")
}

fn is_key(s: &str) -> bool {
    s.strip_prefix("ocu_")
        .is_some_and(|h| !h.is_empty() && h.chars().all(|c| c.is_ascii_hexdigit()))
}

/// The SSH_AUTH_SOCK the tunnel's ssh gets from the service manager that
/// runs it, which need not be this process's.
fn service_agent_socket() -> Result<Option<String>> {
    if cfg!(target_os = "macos") {
        let out = Command::new("launchctl")
            .args(["getenv", "SSH_AUTH_SOCK"])
            .output()
            .context("running launchctl")?;
        let sock = String::from_utf8_lossy(&out.stdout).trim().to_string();
        return Ok(Some(sock).filter(|s| !s.is_empty()));
    }
    let out = Command::new("systemctl")
        .args(["--user", "show-environment"])
        .output()
        .context("running systemctl")?;
    ensure!(
        out.status.success(),
        "no systemd user manager here, and the tunnel runs as a user service"
    );
    Ok(String::from_utf8_lossy(&out.stdout)
        .lines()
        .find_map(|l| l.strip_prefix("SSH_AUTH_SOCK="))
        .map(String::from))
}

/// Logs in the way the tunnel will: unattended, with the service manager's
/// agent. A key that only this terminal can use then fails here, before the
/// remote changes, rather than leaving a tunnel that never comes up.
fn check_unattended_login(t: &Target) -> Result<()> {
    let sock = service_agent_socket()?;
    let mut cmd = Command::new(find_ssh()?);
    cmd.args(ssh_args(t, Mode::Batch, &["true"]))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    match &sock {
        Some(s) => cmd.env("SSH_AUTH_SOCK", s),
        None => cmd.env_remove("SSH_AUTH_SOCK"),
    };
    let out = cmd.output().context("running ssh")?;
    let (runner, fix) = if cfg!(target_os = "macos") {
        ("a login item", "one loaded in the agent or keychain")
    } else {
        (
            "a systemd user service",
            "an agent made visible to services with `systemctl --user import-environment SSH_AUTH_SOCK`",
        )
    };
    ensure!(
        out.status.success(),
        "the tunnel runs as {runner}, which could not log in to {} on its own{}. Use a key that needs no prompt: one without a passphrase (-i KEYFILE), or {fix}",
        t.host,
        detail(&String::from_utf8_lossy(&out.stderr))
    );
    Ok(())
}

/// What to do about a first login the app could not make, having no
/// terminal for ssh's questions.
fn login_hint(host: &str, stderr: &str) -> Option<String> {
    if stderr.contains("Host key verification failed") || stderr.contains("host key is known") {
        Some(format!(
            "This computer does not know {host}'s host key yet. Run `ssh {host}` in a terminal once to check and accept it, then try again."
        ))
    } else if stderr.contains("Permission denied") {
        Some("The key must log in without a prompt: use one without a passphrase, or one loaded in the agent or keychain.".into())
    } else {
        None
    }
}

/// What a running setup reports as it goes.
#[derive(Debug, Clone)]
pub enum Note {
    /// The step it is starting.
    Step(String),
    /// Something it found out.
    Info(String),
    Warning(String),
}

/// A finished setup: the hosts file at `hosts` reaches `name` at `url`.
#[derive(Debug, Clone)]
pub struct Done {
    pub name: String,
    pub url: String,
    pub hosts: PathBuf,
