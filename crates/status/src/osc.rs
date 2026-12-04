//! OSC 7501 (revision 0.4) read from a program's terminal output, as a
//! relay between a terminal and the programs in it reads it: a scanner fed
//! the output a byte at a time (it may come in any chunks), which finds
//! status reports, the protocol's query, and shell prompts (OSC 133 A, where
//! working and blocked records end), and a parser that turns a report into a
//! [`StatusRecord`] the protocol accepts, or nothing, as the spec says.
//!
//! OSC 9;4, the progress many tools already report (ConEmu's, which
//! Windows Terminal, Ghostty and others show), is read as the root record
//! until the output has an OSC 7501 report, after which it's ignored, as
//! the spec says: 0 clears, 1 is working with progress, 2 failed, 3
//! working without, 4 (paused) working.
//!
//! The bytes themselves pass on untouched: the scanner only watches.

use pw_proto::{
    common::{BlockedKind, StatusRecord, WorkState},
    records,
};

/// OSC 7501's longest sequence, in bytes.
pub const MAX_SEQUENCE: usize = 4096;
/// The longest title and message, base64 encoded.
const MAX_TITLE_ENCODED: usize = 256;
const MAX_MESSAGE_ENCODED: usize = 2732;

/// What the scanner found.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Found {
    /// A status report (parsed: a record the protocol accepts).
    Report(StatusRecord),
    /// `OSC 7501 ; ?`: answer with [`QUERY_REPLY`] to say it's understood.
    Query,
    /// A shell prompt began (`OSC 133 ; A`): working and blocked records end.
    Prompt,
}

/// The answer to the query: supported, with exactly the five states and
/// three kinds (the spec's default when none are listed).
pub const QUERY_REPLY: &[u8] = b"\x1b]7501;?\x1b\\";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mode {
    /// Plain output.
    Text,
    /// After ESC.
    Escape,
    /// Inside an OSC we collect (its body so far is in `body`).
    Collect,
    /// Inside an OSC we don't care about, or one too long: wait for its end.
    Skip,
    /// After ESC inside an OSC (ESC \ ends it).
    CollectEscape,
    SkipEscape,
}

/// Watches output for OSC sequences.
#[derive(Clone, Debug)]
pub struct Scanner {
    mode: Mode,
    /// Bound: MAX_SEQUENCE bytes (allocated at construction); a longer sequence is skipped.
    body: Vec<u8>,
    /// An OSC 7501 report came: OSC 9;4 is no longer read.
    reported: bool,
}

impl Default for Scanner {
    fn default() -> Self {
        Scanner { mode: Mode::Text, body: Vec::with_capacity(MAX_SEQUENCE), reported: false }
    }
}

impl Scanner {
    /// Whether the bytes since the last ESC may yet turn out to be an OSC
    /// 7501 query, which a relay answers itself and so holds back rather
    /// than pass on (else the terminal outside would answer too).
    pub fn holding(&self) -> bool {
        matches!(self.mode, Mode::Escape | Mode::Collect | Mode::CollectEscape)
    }

    /// Feeds one byte: what it completes, if anything.
    pub fn push(&mut self, b: u8) -> Option<Found> {
        self.byte(b)
    }

    /// Feeds bytes; calls `found` for each thing found, in order.
    pub fn feed(&mut self, bytes: &[u8], mut found: impl FnMut(Found)) {
        for &b in bytes {
            if let Some(f) = self.byte(b) {
                found(f);
            }
        }
    }

    fn byte(&mut self, b: u8) -> Option<Found> {
        const ESC: u8 = 0x1b;
        const BEL: u8 = 0x07;
        match (self.mode, b) {
            (Mode::Text, ESC) => self.mode = Mode::Escape,
            (Mode::Text, _) => {}
            (Mode::Escape, b']') => {
                self.body.clear();
                self.mode = Mode::Collect;
            }
            (Mode::Escape, ESC) => {}
            (Mode::Escape, _) => self.mode = Mode::Text,
            (Mode::Collect, BEL) => return self.end(),
            (Mode::Collect, ESC) => self.mode = Mode::CollectEscape,
            (Mode::Collect, _) => {
                // Only OSC 7501, 133 and 9;4 are wanted: give up on others early.
                let wanted = |p: &[u8]| [b"7501;".as_slice(), b"133;", b"9;4;"].iter().any(|w| w.starts_with(p) || p.starts_with(w));
                self.body.push(b);
                if self.body.len() > MAX_SEQUENCE || !wanted(&self.body) {
                    self.mode = Mode::Skip;
                }
            }
            (Mode::CollectEscape, b'\\') => return self.end(),
            (Mode::SkipEscape, b'\\') => self.mode = Mode::Text,
            // ESC then anything else ends the OSC unfinished: it begins a new sequence.
            (Mode::CollectEscape | Mode::SkipEscape, b']') => {
                self.body.clear();
                self.mode = Mode::Collect;
            }
            (Mode::CollectEscape | Mode::SkipEscape, ESC) => self.mode = Mode::Escape,
            (Mode::CollectEscape | Mode::SkipEscape, _) => self.mode = Mode::Text,
            (Mode::Skip, BEL) => self.mode = Mode::Text,
            (Mode::Skip, ESC) => self.mode = Mode::SkipEscape,
            (Mode::Skip, _) => {}
        }
        None
    }

    fn end(&mut self) -> Option<Found> {
        self.mode = Mode::Text;
        if let Some(rest) = self.body.strip_prefix(b"7501;") {
            if rest.trim_ascii() == b"?" {
                return Some(Found::Query);
            }
            self.reported = true;
            return parse(rest).map(Found::Report);
        }
        if let Some(rest) = self.body.strip_prefix(b"9;4;") {
            return if self.reported { None } else { progress(rest).map(Found::Report) };
        }
        let prompt = self.body.strip_prefix(b"133;").is_some_and(|rest| rest == b"A" || rest.starts_with(b"A;"));
        prompt.then_some(Found::Prompt)
    }
}

/// A report's pairs (after `OSC 7501 ;`) as a record, or none where the spec
/// says to ignore the report: no state or an unknown one, a malformed id, a
/// title or message that isn't base64 UTF-8 without control characters, or
/// one past its limit. Malformed pairs and unknown keys are skipped, a
/// repeated key takes its last value, and values that don't apply (a kind
/// on a record that isn't blocked, progress out of range or on a record not
/// working or blocked, a bad app name) count as absent.
pub fn parse(pairs: &[u8]) -> Option<StatusRecord> {
    let text = std::str::from_utf8(pairs).ok()?;
    let (mut state, mut id, mut kind, mut progress, mut app, mut title, mut msg) = (None, "", "", None, "", None, None);
    for pair in text.split(':') {
        let Some((key, value)) = pair.split_once('=') else { continue };
        let (key, value) = (key.trim(), value.trim());
        let key_ok = (1..=16).contains(&key.len()) && key.bytes().all(|b| b.is_ascii_lowercase());
        let value_ok = value.bytes().all(|b| b.is_ascii_alphanumeric() || b"_.,+/=-".contains(&b));
        if !key_ok || !value_ok {
            continue;
        }
        match key {
            "state" => state = Some(value),
            "id" => id = value,
            "kind" => kind = value,
            "progress" => progress = Some(value),
            "app" => app = value,
            "title" => title = Some(value),
            "msg" => msg = Some(value),
            _ => {}
        }
    }
    let state = match state? {
        "idle" => WorkState::Idle,
        "working" => WorkState::Working,
        "blocked" => WorkState::Blocked,
        "done" => WorkState::Done,
        "error" => WorkState::Error,
        "clear" => WorkState::None,
        _ => return None,
    };
    if !records::status_id(id) {
        return None;
    }
    if state == WorkState::None {
        return Some(StatusRecord { id: id.into(), ..Default::default() });
    }
    let kind = match (state, kind) {
        (WorkState::Blocked, "permission") => BlockedKind::Permission,
        (WorkState::Blocked, "question") => BlockedKind::Question,
        (WorkState::Blocked, "auth") => BlockedKind::Auth,
        _ => BlockedKind::Unspecified,
    };
    let progress = progress
        .filter(|_| matches!(state, WorkState::Working | WorkState::Blocked))
        .and_then(|p| p.parse::<u32>().ok())
        .filter(|&p| p <= 100);
    let app =
        if (1..=records::MAX_STATUS_APP).contains(&app.len()) && app.bytes().all(|b| b.is_ascii_alphanumeric() || b"_.+-".contains(&b)) {
            app
        } else {
            ""
        };
    let text = |v: Option<&str>, encoded: usize, decoded: usize| -> Option<String> {
        let Some(v) = v else { return Some(String::new()) };
        if v.len() > encoded {
            return None;
        }
        let s = String::from_utf8(base64(v)?).ok()?;
        records::status_text(&s, decoded).then_some(s)
    };
    let title = text(title, MAX_TITLE_ENCODED, records::MAX_STATUS_TITLE)?;
    let message = text(msg, MAX_MESSAGE_ENCODED, records::MAX_STATUS_MESSAGE)?;
    Some(StatusRecord { id: id.into(), state: state as i32, kind: kind as i32, progress, app: app.into(), title, message })
}

/// OSC 9;4's `state;progress` as the root record, or none if it isn't one.
pub fn progress(rest: &[u8]) -> Option<StatusRecord> {
    let text = std::str::from_utf8(rest).ok()?;
    let mut fields = text.split(';');
    let state: u32 = fields.next()?.trim().parse().ok()?;
    let value = fields.next().and_then(|p| p.trim().parse::<u32>().ok()).filter(|&p| p <= 100);
    let (state, progress) = match state {
        0 => return Some(StatusRecord::default()),
        1 | 4 => (WorkState::Working, value),
        2 => (WorkState::Error, None),
        3 => (WorkState::Working, None),
        _ => return None,
    };
    Some(StatusRecord { state: state as i32, progress, ..Default::default() })
}

/// Standard base64, padding optional.
fn base64(s: &str) -> Option<Vec<u8>> {
    let s = s.trim_end_matches('=');
    let mut out = Vec::with_capacity(s.len() * 3 / 4);
    let (mut acc, mut bits) = (0u32, 0);
    for b in s.bytes() {
        let v = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        };
        acc = (acc << 6) | u32::from(v);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
        }
    }
    // Leftover bits must be zero and fewer than a byte (a length of 4n+1 is malformed).
    (bits < 6 && acc & ((1 << bits) - 1) == 0).then_some(out)
}

/// The report as OSC 7501 bytes (for tests, and relays that pass a record on).
pub fn encode(r: &StatusRecord) -> Vec<u8> {
    format!("\x1b]7501;{}\x1b\\", pairs(r)).into_bytes()
}

/// The report's pairs (what follows `OSC 7501 ;`), which [`parse`] reads back.
pub fn pairs(r: &StatusRecord) -> String {
    let state = match crate::state(r) {
        WorkState::None => "clear",
        WorkState::Idle => "idle",
        WorkState::Working => "working",
        WorkState::Blocked => "blocked",
        WorkState::Done => "done",
        WorkState::Error => "error",
    };
    let mut s = format!("state={state}");
    let mut pair = |k: &str, v: &str| {
        if !v.is_empty() {
            s.push_str(&format!(":{k}={v}"));
        }
    };
    pair("id", &r.id);
    pair(
        "kind",
        match BlockedKind::try_from(r.kind) {
            Ok(BlockedKind::Permission) => "permission",
            Ok(BlockedKind::Question) => "question",
            Ok(BlockedKind::Auth) => "auth",
            _ => "",
        },
    );
    pair("progress", &r.progress.map(|p| p.to_string()).unwrap_or_default());
    pair("app", &r.app);
    pair("title", &encode_base64(r.title.as_bytes()));
    pair("msg", &encode_base64(r.message.as_bytes()));
    s
}

fn encode_base64(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let n = chunk.iter().enumerate().fold(0u32, |n, (i, &b)| n | u32::from(b) << (16 - 8 * i));
        for i in 0..=chunk.len() {
            out.push(ALPHABET[(n >> (18 - 6 * i) & 63) as usize] as char);
        }
        for _ in chunk.len()..3 {
            out.push('=');
        }
    }
    out
}
