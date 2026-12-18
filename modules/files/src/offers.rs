//! Files offered to the other side (docs/design/file-transfer.md): a
//! device's to the session (draft 47), the session's apps' to a device
//! (draft 48). Their list as `application/vnd.waymore.file-list`'s bytes,
//! and the other side's reads of them resolved to this side's own paths.
//! Pure: the caller walks and reads the files.

use bytes::Bytes;
use pw_proto::{
    common::{FileEntry, FileList},
    records,
};

/// Lists kept to answer reads from (a paste of an older copy finds its
/// transfer forgotten: its reads are answered missing).
pub const MAX_OFFERS: usize = 4;

/// One thing offered: a file or folder.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    /// Its relative path in the list (`/`-separated names).
    pub path: String,
    pub size: u64,
    pub folder: bool,
    /// This side's own path for it, which is read.
    pub local: String,
}

/// A read resolved: this side's path, and where and how much to read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Read<'a> {
    pub local: &'a str,
    pub offset: u64,
    pub length: u32,
}

#[derive(Debug, Default)]
pub struct Offers {
    last: u32,
    /// Bound: [`MAX_OFFERS`]; past it the oldest is forgotten.
    offers: Vec<(u32, Vec<Entry>)>,
}

impl Offers {
    /// A list of `items`, each a top-level file or folder (its own path its
    /// name) followed by what's in it (paths under that name), as the
    /// list's bytes; a name taken by an earlier item is made unique (`a
    /// (2).txt`). None if the list breaks the protocol's rules (too many
    /// entries, a name that isn't one, a folder missing).
    pub fn offer(&mut self, items: Vec<Vec<Entry>>) -> Option<Bytes> {
        let mut entries: Vec<Entry> = Vec::new();
        for mut item in items {
            let Some(top) = item.first().map(|e| e.path.clone()) else { continue };
            let name = unique(&top, |n| entries.iter().any(|e| e.path == n));
            if name != top {
                for e in &mut item {
                    e.path = format!("{name}{}", e.path.strip_prefix(&top)?);
                }
            }
            entries.extend(item);
            if entries.len() > records::MAX_FILE_ENTRIES {
                return None;
            }
        }
        self.last = self.last.wrapping_add(1);
        let list = FileList {
            transfer: self.last,
            entries: entries.iter().map(|e| FileEntry { path: e.path.clone(), size: e.size, folder: e.folder }).collect(),
        };
        let bytes = records::encode_file_list(&list);
        records::file_list(&bytes).ok()?;
        if self.offers.len() == MAX_OFFERS {
            self.offers.remove(0);
        }
        self.offers.push((self.last, entries));
        Some(bytes)
    }

    /// The other side's read of `transfer`'s `entry`, if it's a file offered and
    /// the bytes are within it (as the list said it was).
    pub fn read(&self, transfer: u32, entry: u32, offset: u64, length: u32) -> Option<Read<'_>> {
        let (_, entries) = self.offers.iter().find(|o| o.0 == transfer)?;
        let e = entries.get(entry as usize).filter(|e| !e.folder)?;
        let within = offset.checked_add(u64::from(length)).is_some_and(|end| end <= e.size);
        (within && length as usize <= records::CLIPBOARD_PART).then_some(Read { local: &e.local, offset, length })
    }
}

/// `name`, or `name (2)`, `name (3)`... (before its extension) if taken.
fn unique(name: &str, taken: impl Fn(&str) -> bool) -> String {
    if !taken(name) {
        return name.to_string();
    }
    let (stem, ext) = match name.rfind('.').filter(|&i| i > 0) {
        Some(i) => name.split_at(i),
        None => (name, ""),
    };
    (2..).map(|n| format!("{stem} ({n}){ext}")).find(|n| !taken(n)).expect("some number is free")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(path: &str, size: u64, local: &str) -> Entry {
        Entry { path: path.into(), size, folder: false, local: local.into() }
    }

    fn folder(path: &str, local: &str) -> Entry {
        Entry { path: path.into(), size: 0, folder: true, local: local.into() }
    }

    #[test]
    fn a_list_names_its_items_and_resolves_reads_to_the_devices_paths() {
        let mut offers = Offers::default();
        let bytes = offers
            .offer(vec![
                vec![file("a.txt", 5, "C:\\one\\a.txt")],
                vec![folder("d", "C:\\d"), file("d/a.txt", 3, "C:\\d\\a.txt")],
                vec![file("a.txt", 9, "C:\\two\\a.txt")],
                vec![folder("d", "C:\\e\\d")],
            ])
            .unwrap();
        let list = records::file_list(&bytes).unwrap();
        let paths: Vec<&str> = list.entries.iter().map(|e| e.path.as_str()).collect();
        assert_eq!(paths, ["a.txt", "d", "d/a.txt", "a (2).txt", "d (2)"]);
        let t = list.transfer;
        assert_eq!(offers.read(t, 3, 4, 5), Some(Read { local: "C:\\two\\a.txt", offset: 4, length: 5 }));
        assert_eq!(offers.read(t, 3, 5, 5), None, "past its end");
        assert_eq!(offers.read(t, 1, 0, 0), None, "a folder");
        assert_eq!(offers.read(t + 1, 0, 0, 1), None, "no such transfer");
    }

    #[test]
    fn lists_that_break_the_rules_arent_offered_and_old_ones_are_forgotten() {
        let mut offers = Offers::default();
        assert_eq!(offers.offer(vec![vec![file("..", 1, "x")]]), None);
        assert_eq!(offers.offer(vec![vec![file("d/a", 1, "x")]]), None, "its folder missing");
        let many = vec![vec![file("f", 0, "x")]; records::MAX_FILE_ENTRIES + 1];
        assert_eq!(offers.offer(many), None);
        let first = records::file_list(&offers.offer(vec![vec![file("f", 1, "x")]]).unwrap()).unwrap().transfer;
        for _ in 0..MAX_OFFERS {
            offers.offer(vec![vec![file("f", 1, "x")]]).unwrap();
        }
        assert_eq!(offers.read(first, 0, 0, 1), None, "forgotten");
    }
}
