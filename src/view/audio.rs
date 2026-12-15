//! Live desktop audio capture over PulseAudio / PipeWire (`parec`).
//!
//! When a browser viewer unmutes a session, [`AudioCapture::start`] spawns
//! `parec -d @DEFAULT_MONITOR@` and reads 20ms stereo `s16le` PCM frames
//! (3840 bytes at 48 kHz) on a background thread into a small bounded queue.
//! If the WebSocket falls behind, older chunks are dropped so audio stays
//! real-time; dropping [`AudioCapture`] kills and reaps `parec` immediately.

use std::io::Read as _;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{self, Receiver, TryRecvError, TrySendError};

use anyhow::{anyhow, Context as _, Result};

/// Sample rate in Hz requested from `parec` and sent in audio frame headers.
pub const SAMPLE_RATE: u32 = 48_000;
/// Number of interleaved audio channels (stereo).
pub const CHANNELS: u8 = 2;
/// 20ms of 48 kHz stereo `s16le` (960 frames * 2 channels * 2 bytes = 3840 bytes).
pub const CHUNK_BYTES: usize = 3_840;
/// Bounded queue depth (8 * 20ms = 160ms max buffered audio).
const QUEUE_DEPTH: usize = 8;

pub enum AudioPoll {
    Chunk(Vec<u8>),
    Empty,
    Stopped,
}

pub struct AudioCapture {
    child: Child,
    rx: Receiver<Vec<u8>>,
}

fn find_parec() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("OCU_PAREC") {
        let path = PathBuf::from(p);
        if path.is_file() {
            return Some(path);
        }
    }
    std::env::var_os("PATH").and_then(|paths| {
        std::env::split_paths(&paths)
            .map(|d| d.join("parec"))
            .find(|p| p.is_file())
    })
}

/// Whether `parec` is available on this system to stream monitor audio.
pub fn is_available() -> bool {
    find_parec().is_some()
}

impl AudioCapture {
    pub fn start() -> Result<Self> {
        let bin = find_parec().ok_or_else(|| {
            anyhow!("parec is not installed (install pulseaudio-utils or pipewire-pulse)")
        })?;
        let mut cmd = Command::new(&bin);
        cmd.args([
            "-d",
            "@DEFAULT_MONITOR@",
            "--raw",
            "--format=s16le",
            "--rate=48000",
            "--channels=2",
            "--latency-msec=20",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());

        #[cfg(target_os = "linux")]
        {
            use std::os::unix::process::CommandExt as _;
            unsafe {
                cmd.pre_exec(|| {
                    libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL);
                    if libc::getppid() == 1 {
                        libc::_exit(1);
                    }
                    Ok(())
                });
            }
        }

        let mut child = cmd
            .spawn()
            .with_context(|| format!("starting {}", bin.display()))?;
        let mut stdout = child
            .stdout
            .take()
            .ok_or_else(|| anyhow!("parec stdout was not piped"))?;
        let (tx, rx) = mpsc::sync_channel::<Vec<u8>>(QUEUE_DEPTH);
        std::thread::Builder::new()
            .name("view-audio".into())
            .spawn(move || {
                let mut buf = [0u8; CHUNK_BYTES];
                while stdout.read_exact(&mut buf).is_ok() {
                    match tx.try_send(buf.to_vec()) {
                        Ok(()) | Err(TrySendError::Full(_)) => {}
                        Err(TrySendError::Disconnected(_)) => break,
                    }
                }
            })?;
        Ok(Self { child, rx })
    }

    pub fn poll(&self) -> AudioPoll {
        match self.rx.try_recv() {
            Ok(chunk) => AudioPoll::Chunk(chunk),
            Err(TryRecvError::Empty) => AudioPoll::Empty,
            Err(TryRecvError::Disconnected) => AudioPoll::Stopped,
        }
    }
}

impl Drop for AudioCapture {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn capture_reads_full_chunks_and_reports_stopped() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = std::env::temp_dir().join(format!("ocu-audio-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let script = dir.join("fake-parec.sh");
        let body = format!(
            "#!/bin/sh\ndd if=/dev/zero bs={} count=1 2>/dev/null\ndd if=/dev/zero bs=100 count=1 2>/dev/null\n",
            CHUNK_BYTES
        );
        std::fs::write(&script, body).unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::env::set_var("OCU_PAREC", &script);
        assert!(is_available());
        let cap = AudioCapture::start().unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let (mut got_chunk, mut got_stopped) = (false, false);
        while std::time::Instant::now() < deadline {
            match cap.poll() {
                AudioPoll::Chunk(c) => {
                    assert_eq!(c.len(), CHUNK_BYTES);
                    got_chunk = true;
                }
                AudioPoll::Empty => std::thread::sleep(std::time::Duration::from_millis(10)),
                AudioPoll::Stopped => {
                    got_stopped = true;
                    break;
                }
            }
        }
        std::env::remove_var("OCU_PAREC");
        drop(cap);
        let _ = std::fs::remove_dir_all(&dir);
        assert!(got_chunk, "never received an audio chunk before timeout");
        assert!(got_stopped, "capture never reported Stopped before timeout");
    }
}
