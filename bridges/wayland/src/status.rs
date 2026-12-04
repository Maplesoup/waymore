//! Program status from inside bridged terminals (AP/VP draft 24): a socket
//! beside the bridge's Wayland socket, `<runtime>/<socket>-status`, where
//! relays (`pw-status-relay`, between a terminal and the shell in it) send
//! the OSC 7501 reports they read from the programs' output, one per line
//! (the pairs after `OSC 7501 ;`). The bridge knows a relay by its process,
//! whose nearest ancestor with a Wayland client here is its terminal, and
//! sets that terminal's window's status.
//!
//! The socket is the bridge's own, between it and the relays it serves: the
//! app protocol never sees it.

use std::{
    io::{BufRead, BufReader, Read},
    os::unix::net::{UnixListener, UnixStream},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};

use smithay::reexports::calloop::channel::Sender;
use tracing::{debug, warn};

/// Relays connected at once; past it a new one is closed at once.
pub(crate) const MAX_RELAYS: usize = 64;
/// OSC 7501's longest sequence: a longer line is dropped.
const MAX_LINE: usize = pw_status::osc::MAX_SEQUENCE;

/// What the relays say, for the bridge's event loop.
pub(crate) enum Relayed {
    /// A report's pairs from relay `relay`, running as process `pid`.
    Report { relay: u64, pid: u32, pairs: String },
    /// The relay went (its shell ended, or it died).
    Gone { relay: u64 },
}

/// The socket's path for the bridge's Wayland socket `socket_name`.
pub(crate) fn path(runtime: &Path, socket_name: &str) -> PathBuf {
    runtime.join(format!("{socket_name}-status"))
}

/// Listens at `path` (replacing a stale socket) on a thread of its own,
/// each relay on another, sending what they say to `out`.
pub(crate) fn serve(path: &Path, out: Sender<Relayed>) -> std::io::Result<()> {
    let _ = std::fs::remove_file(path);
    let listener = UnixListener::bind(path)?;
    let connected = Arc::new(AtomicUsize::new(0));
    std::thread::Builder::new().name("status relays".into()).spawn(move || {
        for (relay, stream) in (1u64..).zip(listener.incoming()) {
            let Ok(stream) = stream else { continue };
            if connected.load(Ordering::Relaxed) >= MAX_RELAYS {
                warn!("status: too many relays; one more closed");
                continue;
            }
            let Ok(cred) = rustix::net::sockopt::socket_peercred(&stream) else { continue };
            let pid = cred.pid.as_raw_nonzero().get() as u32;
            connected.fetch_add(1, Ordering::Relaxed);
            let (out, connected) = (out.clone(), connected.clone());
            let spawned = std::thread::Builder::new().name("status relay".into()).spawn(move || {
                read(relay, pid, stream, &out);
                let _ = out.send(Relayed::Gone { relay });
                connected.fetch_sub(1, Ordering::Relaxed);
            });
            if spawned.is_err() {
                warn!("status: no thread for a relay");
            }
        }
    })?;
    Ok(())
}

fn read(relay: u64, pid: u32, stream: UnixStream, out: &Sender<Relayed>) {
    debug!(relay, pid, "status: a relay connected");
    let mut lines = BufReader::new(stream);
    let mut line = String::new();
    loop {
        line.clear();
        // At most a line's worth (and its newline) at a time.
        match (&mut lines).take(MAX_LINE as u64 + 1).read_line(&mut line) {
            Ok(0) | Err(_) => return,
            Ok(_) if !line.ends_with('\n') => {
                warn!(relay, "status: a line past OSC 7501's limit; the relay is dropped");
                return;
            }
            Ok(_) => {
                let pairs = line.trim_end().to_string();
                if out.send(Relayed::Report { relay, pid, pairs }).is_err() {
                    return;
                }
            }
        }
    }
}
