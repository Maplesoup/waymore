//! The session's apps' files served to a device (draft 48;
//! docs/design/file-transfer.md).
//!
//! An app copied files (`text/uri-list`, or GNOME's copied files: paths on
//! the host's machine). A device that pastes them reads the selection as a
//! file list ([`records::FILE_LIST`]), which the session makes: the app's
//! paths are read through the broker ([`ServeEffect::FetchPaths`]), walked by
//! the storage port ([`Serve::Walk`]) and kept as an offer
//! ([`Offers`](crate::offers::Offers)); the device then pulls their bytes,
//! each read checked against what was offered and carried out by the
//! storage port ([`Serve::Read`]). The device's paths never reach the
//! session nor the session's the device.
//!
//! Pure: what to walk and read comes out as data; what was found comes back
//! in [`Serving::served`].

use bytes::Bytes;
use pw_proto::{common::Selection, records};

use crate::offers::{Entry, Offers};

/// Requests of the broker's own reads that are serving's (the high bit), so
/// they don't meet the puller's.
pub const SERVE_BIT: u32 = 1 << 31;

/// Lists being made at once; past it a device's read is answered missing.
pub const MAX_ASKS: usize = 8;

/// Reads being carried out at once (for all devices); past it a read is
/// answered missing.
pub const MAX_READS: usize = 64;

/// For the storage port, whose answer goes to [`Serving::served`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Serve {
    /// Walk these paths (absolute, this machine's): each a top-level item,
    /// a folder followed by what's in it.
    Walk { request: u32, paths: Vec<String> },
    /// Read `length` bytes of `local` from `offset`.
    Read { request: u32, local: String, offset: u64, length: u32 },
}

/// The storage port's answer to a [`Serve`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Served {
    /// Each path's item, as [`Offers::offer`] takes them (paths that
    /// couldn't be read left out).
    Walked { request: u32, items: Vec<Vec<Entry>> },
    /// Exactly the bytes asked for; None if they couldn't be read.
    Read { request: u32, data: Option<Bytes> },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ServeEffect<V> {
    /// Read the selection as `mime` as the session (the broker's
    /// `Party::Host`), answering [`Serving::paths`] with `request`.
    FetchPaths {
        request: u32,
        selection: Selection,
        mime: String,
    },
    Storage(Serve),
    /// Answer device `to`'s read of the selection as a file list.
    List {
        to: V,
        request: u32,
        data: Option<Bytes>,
    },
    /// Answer device `to`'s read of a file.
    Data {
        to: V,
        read: u32,
        data: Option<Bytes>,
    },
}

/// A device's read of a file offered (VP `FileRead`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FileRead {
    pub read: u32,
    pub transfer: u32,
    pub entry: u32,
    pub offset: u64,
    pub length: u32,
}

struct Ask<V> {
    request: u32,
    to: V,
    theirs: u32,
    /// The type the app's paths are read in.
    mime: &'static str,
}

pub struct Serving<V> {
    offers: Offers,
    /// Bound: [`MAX_ASKS`]; past it refused.
    asks: Vec<Ask<V>>,
    /// Reads out: (ours, device, theirs).
    /// Bound: [`MAX_READS`]; past it refused.
    reads: Vec<(u32, V, u32)>,
    last: u32,
}

impl<V> Default for Serving<V> {
    fn default() -> Self {
        Self { offers: Offers::default(), asks: Vec::with_capacity(MAX_ASKS), reads: Vec::with_capacity(MAX_READS), last: 0 }
    }
}

impl<V: Copy + PartialEq> Serving<V> {
    fn next(&mut self) -> u32 {
        self.last = self.last.wrapping_add(1) & !SERVE_BIT;
        self.last | SERVE_BIT
    }

    /// The type of an app's paths among the types it offered (`text/uri-list`
    /// first), if any: what makes a selection files a device can pull.
    pub fn paths_type(types: &[String]) -> Option<&'static str> {
        [crate::URI_LIST, crate::GNOME_COPIED].into_iter().find(|m| types.iter().any(|t| t == m))
    }

    /// Device `to` reads `selection`, which an app owns offering `types`,
    /// as a file list (its request `theirs`): answered missing unless the
    /// types have its paths.
    pub fn ask(&mut self, to: V, theirs: u32, selection: Selection, types: &[String], out: &mut Vec<ServeEffect<V>>) {
        let mime = Self::paths_type(types);
        let Some(mime) = mime.filter(|_| self.asks.len() < MAX_ASKS) else {
            return out.push(ServeEffect::List { to, request: theirs, data: None });
        };
        let request = self.next();
        self.asks.push(Ask { request, to, theirs, mime });
        out.push(ServeEffect::FetchPaths { request, selection, mime: mime.to_string() });
    }

    /// The app's answer to [`ServeEffect::FetchPaths`] `request`: its paths
    /// are walked.
    pub fn paths(&mut self, request: u32, data: Option<Bytes>, out: &mut Vec<ServeEffect<V>>) {
        let Some(at) = self.asks.iter().position(|a| a.request == request) else { return };
        let mime = self.asks[at].mime;
        let paths = data.map(|d| paths_of(mime, &d)).unwrap_or_default();
        if paths.is_empty() {
            let ask = self.asks.remove(at);
            return out.push(ServeEffect::List { to: ask.to, request: ask.theirs, data: None });
        }
        out.push(ServeEffect::Storage(Serve::Walk { request, paths }));
    }

    /// The storage port's answer.
    pub fn served(&mut self, served: Served, out: &mut Vec<ServeEffect<V>>) {
        match served {
            Served::Walked { request, items } => {
                let Some(at) = self.asks.iter().position(|a| a.request == request) else { return };
                let ask = self.asks.remove(at);
                let data = if items.is_empty() { None } else { self.offers.offer(items) };
                out.push(ServeEffect::List { to: ask.to, request: ask.theirs, data });
            }
            Served::Read { request, data } => {
                let Some(at) = self.reads.iter().position(|r| r.0 == request) else { return };
                let (_, to, read) = self.reads.remove(at);
                out.push(ServeEffect::Data { to, read, data });
            }
        }
    }

    /// Device `to` reads bytes of a file offered: read if it was offered
    /// and they're within it, else answered missing.
    pub fn read(&mut self, to: V, asked: FileRead, out: &mut Vec<ServeEffect<V>>) {
        let FileRead { read, transfer, entry, offset, length } = asked;
        let local = match self.offers.read(transfer, entry, offset, length) {
            Some(r) if self.reads.len() < MAX_READS => r.local.to_string(),
            _ => return out.push(ServeEffect::Data { to, read, data: None }),
        };
        let request = self.next();
        self.reads.push((request, to, read));
        out.push(ServeEffect::Storage(Serve::Read { request, local, offset, length }));
    }

    /// The device went: its asks and reads are forgotten.
    pub fn device_gone(&mut self, gone: V) {
        self.asks.retain(|a| a.to != gone);
        self.reads.retain(|r| r.1 != gone);
    }

    pub fn reads_out(&self) -> usize {
        self.reads.len()
    }
}

/// The local paths in a `text/uri-list` or GNOME's copied files: `file://`
/// URIs on this machine (no host, or `localhost`), percent-decoded, UTF-8,
/// absolute; anything else left out. At most
/// [`records::MAX_FILE_ENTRIES`].
pub fn paths_of(mime: &str, data: &[u8]) -> Vec<String> {
    let Ok(text) = std::str::from_utf8(data) else { return Vec::new() };
    let mut lines = text.lines().map(str::trim).filter(|l| !l.is_empty() && !l.starts_with('#'));
    // GNOME's: "copy" or "cut", then a URI a line.
    if mime == crate::GNOME_COPIED {
        lines.next();
    }
    lines
        .filter_map(|l| l.strip_prefix("file://"))
        .filter_map(|rest| rest.strip_prefix("localhost").or(Some(rest)))
        .filter(|p| p.starts_with('/'))
        .filter_map(decode)
        .take(records::MAX_FILE_ENTRIES)
        .collect()
}

/// `s` with its `%XX` escapes decoded; None if one is malformed or the
/// result isn't UTF-8 (or has a NUL).
fn decode(s: &str) -> Option<String> {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hex = std::str::from_utf8(bytes.get(i + 1..i + 3)?).ok()?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok().filter(|s| !s.contains('\0'))
}

#[cfg(test)]
mod tests {
    use super::*;

    type Fx = ServeEffect<char>;

    fn file(path: &str, size: u64, local: &str) -> Entry {
        Entry { path: path.into(), size, folder: false, local: local.into() }
    }

    #[test]
    fn uri_lists_give_their_local_paths_only() {
        let list = b"# a comment\r\nfile:///home/me/a%20b.txt\r\nfile://localhost/tmp/c\r\nhttps://example.com/x\r\nfile://other/x\r\nfile:///bad%zz\r\n";
        assert_eq!(paths_of(crate::URI_LIST, list), ["/home/me/a b.txt", "/tmp/c"]);
        assert_eq!(paths_of(crate::GNOME_COPIED, b"copy\nfile:///x/y\nfile:///z"), ["/x/y", "/z"]);
        assert_eq!(paths_of(crate::URI_LIST, b"file:///a%00b"), Vec::<String>::new(), "a NUL");
        let many = "file:///f\n".repeat(records::MAX_FILE_ENTRIES + 3);
        assert_eq!(paths_of(crate::URI_LIST, many.as_bytes()).len(), records::MAX_FILE_ENTRIES);
    }

    #[test]
    fn a_devices_read_of_an_apps_files_is_listed_walked_and_served() {
        let mut s = Serving::<char>::default();
        let mut out = Vec::new();
        let types = vec!["text/plain".to_string(), crate::URI_LIST.to_string()];
        s.ask('v', 7, Selection::Clipboard, &types, &mut out);
        let [Fx::FetchPaths { request, selection: Selection::Clipboard, mime }] = &out[..] else { panic!("{out:?}") };
        assert_eq!(mime, crate::URI_LIST);
        let request = *request;
        assert!(request & SERVE_BIT != 0);
        out.clear();
        s.paths(request, Some(Bytes::from_static(b"file:///home/me/a.txt\r\n")), &mut out);
        assert_eq!(out, [Fx::Storage(Serve::Walk { request, paths: vec!["/home/me/a.txt".into()] })]);
        out.clear();
        s.served(Served::Walked { request, items: vec![vec![file("a.txt", 10, "/home/me/a.txt")]] }, &mut out);
        let [Fx::List { to: 'v', request: 7, data: Some(list) }] = &out[..] else { panic!("{out:?}") };
        let list = records::file_list(list).unwrap();
        assert_eq!((list.entries[0].path.as_str(), list.entries[0].size), ("a.txt", 10));
        out.clear();
        // Reads: within the file, carried out; else missing.
        let read = |read, transfer, offset| FileRead { read, transfer, entry: 0, offset, length: 6 };
        s.read('v', read(1, list.transfer, 4), &mut out);
        let [Fx::Storage(Serve::Read { request: r, local, offset: 4, length: 6 })] = &out[..] else { panic!("{out:?}") };
        assert_eq!(local, "/home/me/a.txt");
        let r = *r;
        out.clear();
        s.read('v', read(2, list.transfer, 8), &mut out);
        s.read('v', read(3, list.transfer + 1, 0), &mut out);
        assert_eq!(out, [Fx::Data { to: 'v', read: 2, data: None }, Fx::Data { to: 'v', read: 3, data: None }]);
        out.clear();
        s.served(Served::Read { request: r, data: Some(Bytes::from_static(b"456789")) }, &mut out);
        assert_eq!(out, [Fx::Data { to: 'v', read: 1, data: Some(Bytes::from_static(b"456789")) }]);
    }

    #[test]
    fn nothing_to_serve_is_answered_missing_and_a_device_gone_is_forgotten() {
        let mut s = Serving::<char>::default();
        let mut out = Vec::new();
        let types = vec![crate::URI_LIST.to_string()];
        s.ask('v', 0, Selection::Clipboard, &["text/plain".to_string()], &mut out);
        assert_eq!(out, [Fx::List { to: 'v', request: 0, data: None }], "no paths offered");
        out.clear();
        s.ask('v', 1, Selection::Clipboard, &types, &mut out);
        let Fx::FetchPaths { request, .. } = out[0].clone() else { panic!() };
        out.clear();
        s.paths(request, Some(Bytes::from_static(b"https://x/y")), &mut out);
        assert_eq!(out, [Fx::List { to: 'v', request: 1, data: None }]);
        out.clear();
        // Walked to nothing (the files went): missing.
        s.ask('v', 2, Selection::Clipboard, &types, &mut out);
        let Fx::FetchPaths { request, .. } = out[0].clone() else { panic!() };
        s.paths(request, Some(Bytes::from_static(b"file:///gone")), &mut out);
        out.clear();
        s.served(Served::Walked { request, items: Vec::new() }, &mut out);
        assert_eq!(out, [Fx::List { to: 'v', request: 2, data: None }]);
        // At the limit of asks: refused.
        out.clear();
        for i in 0..MAX_ASKS as u32 + 1 {
            s.ask('w', 10 + i, Selection::Clipboard, &types, &mut out);
        }
        assert_eq!(out.last(), Some(&Fx::List { to: 'w', request: 10 + MAX_ASKS as u32, data: None }));
        s.device_gone('w');
        out.clear();
        s.ask('v', 3, Selection::Clipboard, &types, &mut out);
        assert!(matches!(out[..], [Fx::FetchPaths { .. }]), "room again: {out:?}");
    }
}
