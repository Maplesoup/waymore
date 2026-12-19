//! An app's copied files onto the device as downloads (draft 48). A page
//! can't put files on the device's clipboard, so when the session's
//! clipboard holds files the page offers to download them: the viewer SDK
//! pulls them as for any device's paste (`Viewer::set_transfers`, the
//! files core), into this store, the page's memory standing for the
//! transfers folder; the paste's answer names the transfer's top-level
//! entries, which become one download: a file alone as itself, anything
//! more (several files, folders) as one ZIP, stored uncompressed.
//!
//! Pure: the store's operations in, a download's name and bytes out.

use std::collections::BTreeMap;

use bytes::Bytes;
use pw_files::Store;

/// The transfers folder's root the SDK is given (`Viewer::set_transfers`):
/// a name only, nothing on the device has it.
pub const ROOT: &str = "/transfers";

/// What the page keeps: the files core's own limits bound it (its
/// `kept_bytes` past which it removes old transfers, and `jobs`).
pub fn limits() -> pw_files::Limits {
    pw_files::Limits { jobs: 2, kept_bytes: 256 << 20, ..Default::default() }
}

/// One transfer's entries, by path: a folder, or a file's bytes.
type Job = BTreeMap<String, Option<Vec<u8>>>;

/// The transfers pulled, as the files core made them.
#[derive(Default)]
pub struct Downloads {
    /// Bound: the files core's `limits().jobs` (it removes the oldest
    /// first), each job's bytes its `kept_bytes`.
    jobs: BTreeMap<u32, Job>,
}

/// A download: what it's called and what's in it.
#[derive(Debug, PartialEq)]
pub struct Download {
    pub name: String,
    pub bytes: Vec<u8>,
}

impl Downloads {
    /// Carries out one of the store's operations.
    pub fn apply(&mut self, op: &Store) {
        match op {
            Store::Folder { job, path } if path.is_empty() => {
                self.jobs.insert(*job, Job::new());
            }
            Store::Folder { job, path } => {
                if let Some(j) = self.jobs.get_mut(job) {
                    j.insert(path.clone(), None);
                }
            }
            Store::File { job, path, size } => {
                if let Some(j) = self.jobs.get_mut(job) {
                    // The core keeps sizes within `kept_bytes`.
                    j.insert(path.clone(), Some(vec![0; usize::try_from(*size).unwrap_or(0)]));
                }
            }
            Store::Write { job, path, offset, data } => {
                let file = self.jobs.get_mut(job).and_then(|j| j.get_mut(path)).and_then(Option::as_mut);
                if let (Some(file), Ok(at)) = (file, usize::try_from(*offset))
                    && let Some(to) = file.get_mut(at..at + data.len())
                {
                    to.copy_from_slice(data);
                }
            }
            Store::Remove { job } => {
                self.jobs.remove(job);
            }
        }
    }

    /// What a paste answered (`text/uri-list` of the transfer's top-level
    /// entries, under [`ROOT`]) as one download. None: nothing pulled.
    pub fn download(&self, answer: &Bytes) -> Option<Download> {
        let tops: Vec<(u32, String)> =
            std::str::from_utf8(answer).ok()?.lines().filter(|l| !l.is_empty() && !l.starts_with('#')).filter_map(entry).collect();
        let job = tops.first()?.0;
        let entries = self.jobs.get(&job)?;
        if let [(_, top)] = tops.as_slice()
            && let Some(Some(bytes)) = entries.get(top)
        {
            return Some(Download { name: top.clone(), bytes: bytes.clone() });
        }
        // Everything under the tops the answer named.
        let wanted = |path: &str| tops.iter().any(|(j, t)| *j == job && (path == t || path.starts_with(&format!("{t}/"))));
        let picked: Vec<(&str, Option<&[u8]>)> =
            entries.iter().filter(|(p, _)| wanted(p)).map(|(p, d)| (p.as_str(), d.as_deref())).collect();
        if picked.is_empty() {
            return None;
        }
        let name = match tops.as_slice() {
            [(_, top)] => format!("{top}.zip"),
            _ => "Copied files.zip".to_string(),
        };
        Some(Download { name, bytes: zip(&picked) })
    }
}

/// A URI of the answer as its job and top-level path.
fn entry(uri: &str) -> Option<(u32, String)> {
    let path = decode(uri.trim().strip_prefix("file://")?)?;
    let rest = path.strip_prefix(ROOT)?.strip_prefix('/')?;
    let (job, top) = rest.split_once('/')?;
    Some((job.parse().ok()?, top.to_string()))
}

/// Percent-decoding (`pw_files::file_uri`'s encoding undone).
fn decode(s: &str) -> Option<String> {
    let mut out = Vec::with_capacity(s.len());
    let mut bytes = s.bytes();
    while let Some(b) = bytes.next() {
        if b == b'%' {
            let hex = [bytes.next()?, bytes.next()?];
            out.push(u8::from_str_radix(std::str::from_utf8(&hex).ok()?, 16).ok()?);
        } else {
            out.push(b);
        }
    }
    String::from_utf8(out).ok()
}

/// A ZIP of `entries` (paths with their bytes, or folders), stored without
/// compression, names in UTF-8. Sizes fit ZIP's 32 bits: the store keeps
/// at most [`limits`]' `kept_bytes`.
pub fn zip(entries: &[(&str, Option<&[u8]>)]) -> Vec<u8> {
    // 1980-01-01 00:00, DOS's first day: the files' times aren't carried.
    const DATE: u16 = 0x21;
    const UTF8: u16 = 1 << 11;
    let mut out = Vec::new();
    let mut central = Vec::new();
    for &(path, data) in entries {
        let name = match data {
            Some(_) => path.to_string(),
            None => format!("{path}/"),
        };
        let data = data.unwrap_or(&[]);
        let (crc, size) = (crc32fast::hash(data), data.len() as u32);
        let offset = out.len() as u32;
        let fields = |out: &mut Vec<u8>| {
            for v in [20u16, UTF8, 0, 0, DATE] {
                out.extend_from_slice(&v.to_le_bytes());
            }
            for v in [crc, size, size] {
                out.extend_from_slice(&v.to_le_bytes());
            }
            out.extend_from_slice(&(name.len() as u16).to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
        };
        out.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
        fields(&mut out);
        out.extend_from_slice(name.as_bytes());
        out.extend_from_slice(data);
        central.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
        central.extend_from_slice(&20u16.to_le_bytes());
        fields(&mut central);
        // Comment length, disk, internal attributes; external (a folder's
        // MS-DOS directory bit); where its local header is.
        central.extend_from_slice(&[0; 6]);
        central.extend_from_slice(&(if name.ends_with('/') { 0x10u32 } else { 0 }).to_le_bytes());
        central.extend_from_slice(&offset.to_le_bytes());
        central.extend_from_slice(name.as_bytes());
    }
    let (at, length, count) = (out.len() as u32, central.len() as u32, entries.len() as u16);
    out.extend_from_slice(&central);
    out.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
    out.extend_from_slice(&[0; 4]);
    for v in [count, count] {
        out.extend_from_slice(&v.to_le_bytes());
    }
    for v in [length, at] {
        out.extend_from_slice(&v.to_le_bytes());
    }
    out.extend_from_slice(&[0; 2]);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pulled(downloads: &mut Downloads, job: u32, entries: &[(&str, Option<&[u8]>)]) {
        downloads.apply(&Store::Folder { job, path: String::new() });
        for &(path, data) in entries {
            match data {
                None => downloads.apply(&Store::Folder { job, path: path.into() }),
                Some(d) => {
                    downloads.apply(&Store::File { job, path: path.into(), size: d.len() as u64 });
                    // In two writes, the second first, as reads may answer.
                    let half = d.len() / 2;
                    for (offset, part) in [(half, &d[half..]), (0, &d[..half])] {
                        let data = Bytes::copy_from_slice(part);
                        downloads.apply(&Store::Write { job, path: path.into(), offset: offset as u64, data });
                    }
                }
            }
        }
    }

    fn answer(job: u32, tops: &[&str]) -> Bytes {
        tops.iter().map(|t| pw_files::file_uri(&format!("{ROOT}/{job}/{t}")) + "\r\n").collect::<String>().into()
    }

    #[test]
    fn a_file_alone_is_downloaded_as_itself() {
        let mut d = Downloads::default();
        pulled(&mut d, 3, &[("a note é.txt", Some(b"remember the bread"))]);
        let got = d.download(&answer(3, &["a note é.txt"])).unwrap();
        assert_eq!(got, Download { name: "a note é.txt".into(), bytes: b"remember the bread".to_vec() });
    }

    #[test]
    fn folders_and_several_files_are_one_zip_of_what_was_named() {
        let mut d = Downloads::default();
        let big: Vec<u8> = (0..70_000u32).map(|i| (i % 251) as u8).collect();
        pulled(&mut d, 1, &[("docs", None), ("docs/big.raw", Some(&big)), ("docs/sub", None), ("one.txt", Some(b"one"))]);
        let got = d.download(&answer(1, &["docs", "one.txt"])).unwrap();
        assert_eq!(got.name, "Copied files.zip");
        let want = zip(&[("docs", None), ("docs/big.raw", Some(&big)), ("docs/sub", None), ("one.txt", Some(b"one"))]);
        assert_eq!(got.bytes, want);
        let folder = d.download(&answer(1, &["docs"])).unwrap();
        assert_eq!(folder.name, "docs.zip");
        assert_eq!(folder.bytes, zip(&[("docs", None), ("docs/big.raw", Some(&big)), ("docs/sub", None)]));
    }

    #[test]
    fn the_zip_is_one_unzip_reads() {
        // The layout's fixed fields, read back as an unzipper does: the end
        // record finds the central directory, which finds each entry.
        let bytes = zip(&[("d", None), ("d/x.txt", Some(b"hello"))]);
        let end = bytes.len() - 22;
        assert_eq!(&bytes[end..end + 4], &0x0605_4b50u32.to_le_bytes());
        let u16_at = |at: usize| u16::from_le_bytes([bytes[at], bytes[at + 1]]) as usize;
        let u32_at = |at: usize| u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap()) as usize;
        assert_eq!(u16_at(end + 10), 2);
        let mut at = u32_at(end + 16);
        let mut seen = Vec::new();
        for _ in 0..2 {
            assert_eq!(u32_at(at), 0x0201_4b50);
            let (crc, size, name_len, local) = (u32_at(at + 16), u32_at(at + 24), u16_at(at + 28), u32_at(at + 42));
            let name = String::from_utf8(bytes[at + 46..at + 46 + name_len].to_vec()).unwrap();
            assert_eq!(u32_at(local), 0x0403_4b50);
            let data = &bytes[local + 30 + name_len..][..size];
            assert_eq!(crc32fast::hash(data) as usize, crc);
            seen.push((name, data.to_vec()));
            at += 46 + name_len;
        }
        assert_eq!(seen, [("d/".to_string(), vec![]), ("d/x.txt".to_string(), b"hello".to_vec())]);
    }

    #[test]
    fn removed_or_unknown_transfers_download_nothing() {
        let mut d = Downloads::default();
        pulled(&mut d, 2, &[("x", Some(b"x"))]);
        d.apply(&Store::Remove { job: 2 });
        assert_eq!(d.download(&answer(2, &["x"])), None);
        assert_eq!(d.download(&Bytes::from_static(b"file:///elsewhere/2/x\r\n")), None);
        assert_eq!(d.download(&Bytes::new()), None);
    }
}
