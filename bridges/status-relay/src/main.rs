//! pw-status-relay: puts a terminal of its own between the terminal you're in
//! and your shell (or a command), passes every byte on untouched both ways,
//! and reads the OSC 7501 program status reports its programs print (a
//! coding agent waiting on you, a build's progress). It sends them to the
//! Wayland bridge the terminal runs under, which sets the terminal window's
//! status in the session, so viewers show it and tell you when something
//! waits on you. Under no bridge it only passes bytes on.
//!
//!     pw-status-relay                 # your $SHELL
//!     pw-status-relay -- claude       # a command
//!
//! For foot, once: `shell=pw-status-relay` in foot.ini's [main].
//!
//! It answers OSC 7501's query itself (and holds the query back from the
//! terminal outside, which would answer too), ends working and blocked
//! records at each shell prompt (OSC 133 A) and when the shell ends, as the
//! spec says, and passes the reports themselves on, for terminals outside
//! that show them.

use std::{
    io::{Read, Write},
    os::unix::net::UnixStream,
    path::PathBuf,
    sync::{Arc, Mutex, mpsc},
    time::{Duration, Instant},
};

use anyhow::Context;
use portable_pty::{CommandBuilder, PtySize, native_pty_system};
use pw_proto::common::StatusRecord;
use pw_status::{
    Records,
    osc::{self, Found, Scanner},
};

/// How long a possible query is held back while nothing more comes.
const HOLD: Duration = Duration::from_millis(10);
/// How often the terminal's size is looked at (to pass a resize on).
const RESIZE_EVERY: Duration = Duration::from_millis(250);

fn main() -> anyhow::Result<()> {
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().is_some_and(|a| a == "--") {
        args.remove(0);
    }
    if args.first().is_some_and(|a| a == "-h" || a == "--help") {
        println!("usage: pw-status-relay [-- command args...]   (default: $SHELL)");
        return Ok(());
    }
    let command = if args.is_empty() { vec![std::env::var("SHELL").unwrap_or_else(|_| "/bin/sh".into())] } else { args };

    let pty = native_pty_system().openpty(size()).context("opening a terminal")?;
    let mut cmd = CommandBuilder::new(&command[0]);
    cmd.args(&command[1..]);
    if let Ok(dir) = std::env::current_dir() {
        cmd.cwd(dir);
    }
    let mut child = pty.slave.spawn_command(cmd).with_context(|| format!("running {}", command[0]))?;
    drop(pty.slave);
    let mut output = pty.master.try_clone_reader()?;
    let input = Arc::new(Mutex::new(pty.master.take_writer()?));

    let raw = Raw::enter();
    // Your keys to the shell.
    let keys = input.clone();
    std::thread::spawn(move || {
        let mut buf = [0u8; 4096];
        let mut stdin = std::io::stdin().lock();
        while let Ok(n) = stdin.read(&mut buf) {
            if n == 0 || keys.lock().unwrap().write_all(&buf[..n]).is_err() {
                break;
            }
        }
    });
    // The shell's output, read on a thread of its own.
    let (tx, rx) = mpsc::channel::<Vec<u8>>();
    std::thread::spawn(move || {
        let mut buf = [0u8; 16384];
        while let Ok(n) = output.read(&mut buf) {
            if n == 0 || tx.send(buf[..n].to_vec()).is_err() {
                break;
            }
        }
    });

    let mut relay = Relay { scanner: Scanner::default(), held: Vec::new(), records: Records::default(), bridge: bridge() };
    let mut stdout = std::io::stdout().lock();
    let mut out = Vec::with_capacity(32 * 1024);
    let (mut last_size, mut sized) = (size(), Instant::now());
    loop {
        match rx.recv_timeout(HOLD) {
            Ok(chunk) => {
                for &b in &chunk {
                    if let Some(reply) = relay.byte(b, &mut out) {
                        let _ = input.lock().unwrap().write_all(reply);
                    }
                }
            }
            // Nothing more came: a held ESC was nothing to wait for.
            Err(mpsc::RecvTimeoutError::Timeout) => out.append(&mut relay.held),
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
        if !out.is_empty() {
            let _ = stdout.write_all(&out).and_then(|()| stdout.flush());
            out.clear();
        }
        if sized.elapsed() >= RESIZE_EVERY {
            sized = Instant::now();
            let now = size();
            if (now.rows, now.cols) != (last_size.rows, last_size.cols) {
                let _ = pty.master.resize(now);
                last_size = now;
            }
        }
    }
    let _ = stdout.write_all(&relay.held);
    let _ = stdout.flush();
    // The shell ended: its work ends with it.
    relay.end_work();
    let code = child.wait().map(|s| s.exit_code()).unwrap_or(1);
    drop(raw);
    std::process::exit(code as i32);
}

struct Relay {
    scanner: Scanner,
    /// Bound: osc::MAX_SEQUENCE plus 2 (the scanner stops holding past a sequence's limit).
    /// Output held back while it may be a query.
    held: Vec<u8>,
    records: Records,
    bridge: Option<UnixStream>,
}

impl Relay {
    /// One byte of the shell's output: passed on to `out` (or held a
    /// moment); a reply for the shell when it was the end of a query.
    fn byte(&mut self, b: u8, out: &mut Vec<u8>) -> Option<&'static [u8]> {
        self.held.push(b);
        let found = self.scanner.push(b);
        match found {
            Some(Found::Query) => {
                self.held.clear();
                return Some(osc::QUERY_REPLY);
            }
            Some(Found::Report(record)) => {
                self.records.apply(record.clone());
                self.send(&record);
            }
            Some(Found::Prompt) => self.end_work(),
            None => {}
        }
        if !self.scanner.holding() {
            out.append(&mut self.held);
        }
        None
    }

    /// Working and blocked records end (a prompt, or the shell's end).
    fn end_work(&mut self) {
        for id in self.records.end_work() {
            self.send(&StatusRecord { id, ..Default::default() });
        }
    }

    fn send(&mut self, record: &StatusRecord) {
        if let Some(bridge) = &mut self.bridge
            && writeln!(bridge, "{}", osc::pairs(record)).is_err()
        {
            self.bridge = None;
        }
    }
}

/// The bridge's status socket, beside the Wayland socket the terminal runs
/// on: none outside a bridge (a desktop's own Wayland has none).
fn bridge() -> Option<UnixStream> {
    let display = PathBuf::from(std::env::var_os("WAYLAND_DISPLAY")?);
    let path = if display.is_absolute() { display } else { PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR")?).join(display) };
    let mut name = path.into_os_string();
    name.push("-status");
    UnixStream::connect(name).ok()
}

/// The size of the terminal we're in (80 x 24 when not in one).
fn size() -> PtySize {
    match rustix::termios::tcgetwinsize(std::io::stdin()) {
        Ok(w) if w.ws_row > 0 && w.ws_col > 0 => {
            PtySize { rows: w.ws_row, cols: w.ws_col, pixel_width: w.ws_xpixel, pixel_height: w.ws_ypixel }
        }
        _ => PtySize::default(),
    }
}

/// The terminal we're in, in raw mode while we run (keys pass straight to
/// the shell's terminal, which does its own line editing and signals).
struct Raw(Option<rustix::termios::Termios>);

impl Raw {
    fn enter() -> Raw {
        let stdin = std::io::stdin();
        let Ok(was) = rustix::termios::tcgetattr(&stdin) else { return Raw(None) };
        let mut raw = was.clone();
        raw.make_raw();
        let _ = rustix::termios::tcsetattr(&stdin, rustix::termios::OptionalActions::Now, &raw);
        Raw(Some(was))
    }
}

impl Drop for Raw {
    fn drop(&mut self) {
        if let Some(was) = &self.0 {
            let _ = rustix::termios::tcsetattr(std::io::stdin(), rustix::termios::OptionalActions::Now, was);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn relay() -> Relay {
        Relay { scanner: Scanner::default(), held: Vec::new(), records: Records::default(), bridge: None }
    }

    /// Everything but the query passes on unchanged, however it's cut.
    #[test]
    fn output_passes_on_untouched_but_the_query_which_is_answered() {
        let query = b"\x1b]7501;?\x1b\\";
        let report = b"\x1b]7501;state=working:progress=5\x07";
        let text = b"plain \x1b[1mbold\x1b[0m \x1b]0;title\x07 \xe6\x97\xa5 \x1b]133;A\x07$ ".to_vec();
        let all = [text.as_slice(), query, report, b"done\r\n"].concat();
        for cut in 1..all.len() {
            let (mut r, mut out, mut replies) = (relay(), Vec::new(), 0);
            for chunk in all.chunks(cut) {
                for &b in chunk {
                    replies += usize::from(r.byte(b, &mut out).is_some());
                }
            }
            out.append(&mut r.held);
            assert_eq!(out, [text.as_slice(), report, b"done\r\n"].concat(), "cut {cut}");
            assert_eq!(replies, 1, "the query answered once");
            assert!(r.records.get("").is_some(), "the report was read");
        }
    }

    #[test]
    fn a_prompt_ends_work_but_not_finished_work() {
        let mut r = relay();
        let mut out = Vec::new();
        for &b in b"\x1b]7501;state=done:id=old\x07\x1b]7501;state=blocked:id=ask\x07\x1b]133;A\x07".iter() {
            r.byte(b, &mut out);
        }
        assert!(r.records.get("old").is_some());
        assert!(r.records.get("ask").is_none(), "blocked ends at the prompt");
    }
}
