//! Files this device offers the session (draft 47): copied or dragged from
//! the desktop's programs. Their list is made by walking them (folders and
//! what's in them, to the protocol's limits), kept by
//! [`pw_viewer_sdk::files::Offers`], and the host's reads of them answered
//! from the files themselves. Shared by the backends, which offer, and the
//! presenter, which answers.

use std::{
    io::{Read, Seek, SeekFrom},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

use pw_viewer_sdk::{
    UiEvent,
    files::{Entry, Offers},
};
use tokio::sync::mpsc::UnboundedSender;

#[derive(Clone)]
pub(crate) struct OfferedFiles {
    offers: Arc<Mutex<Offers>>,
    ui: UnboundedSender<UiEvent>,
}

impl OfferedFiles {
    pub(crate) fn new(ui: UnboundedSender<UiEvent>) -> Self {
        Self { offers: Arc::default(), ui }
    }

    /// The list of `paths` (files and folders) as its type's bytes; None if
    /// none can be read or the list is past the protocol's limits.
    pub(crate) fn offer(&self, paths: &[PathBuf]) -> Option<bytes::Bytes> {
        let mut items = Vec::new();
        let mut count = 0;
        for path in paths {
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else { continue };
            let mut item = Vec::new();
            walk(path, name.to_string(), &mut item, &mut count);
            if !item.is_empty() {
                items.push(item);
            }
        }
        if items.is_empty() || count > pw_proto::records::MAX_FILE_ENTRIES {
            return None;
        }
        self.offers.lock().ok()?.offer(items)
    }

    /// Answers the host's read (draft 47) from the file; true: answered.
    pub(crate) fn read(&self, read: u32, transfer: u32, entry: u32, offset: u64, length: u32) -> bool {
        let local = {
            let Ok(offers) = self.offers.lock() else { return false };
            match offers.read(transfer, entry, offset, length) {
                Some(r) => PathBuf::from(r.local),
                None => return false,
            }
        };
        let data = read_at(&local, offset, length).ok().map(bytes::Bytes::from);
        if data.is_none() {
            tracing::debug!(path = %local.display(), offset, length, "a file offered couldn't be read");
        }
        self.ui.send(UiEvent::FileData { read, data }).is_ok()
    }
}

/// `path` and, if it's a folder, what's in it, named under `name`; links
/// to folders aren't followed (they may loop); past the protocol's entries,
/// `count` says so and the walk stops.
fn walk(path: &Path, name: String, out: &mut Vec<Entry>, count: &mut usize) {
    if *count > pw_proto::records::MAX_FILE_ENTRIES || !pw_proto::records::file_path(&name) {
        return;
    }
    let Some(local) = path.to_str().map(str::to_string) else { return };
    let Ok(link) = std::fs::symlink_metadata(path) else { return };
    let Ok(meta) = std::fs::metadata(path) else { return };
    *count += 1;
    if meta.is_dir() {
        if link.file_type().is_symlink() {
            *count -= 1;
            return;
        }
        out.push(Entry { path: name.clone(), size: 0, folder: true, local });
        let Ok(dir) = std::fs::read_dir(path) else { return };
        let mut children: Vec<_> = dir.flatten().collect();
        children.sort_by_key(|c| c.file_name());
        for child in children {
            if let Some(n) = child.file_name().to_str() {
                walk(&child.path(), format!("{name}/{n}"), out, count);
            }
        }
    } else if meta.is_file() {
        out.push(Entry { path: name, size: meta.len(), folder: false, local });
    } else {
        *count -= 1;
    }
}

fn read_at(path: &Path, offset: u64, length: u32) -> std::io::Result<Vec<u8>> {
    let mut file = std::fs::File::open(path)?;
    file.seek(SeekFrom::Start(offset))?;
    let mut data = vec![0; length as usize];
    file.read_exact(&mut data)?;
    Ok(data)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn files_and_folders_offered_are_listed_and_read() {
        let dir = std::env::temp_dir().join(format!("pwoffer{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("folder/sub")).unwrap();
        std::fs::write(dir.join("a.txt"), b"hello").unwrap();
        std::fs::write(dir.join("folder/sub/b"), b"0123456789").unwrap();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let files = OfferedFiles::new(tx);
        let bytes = files.offer(&[dir.join("a.txt"), dir.join("folder"), dir.join("missing")]).unwrap();
        let list = pw_proto::records::file_list(&bytes).unwrap();
        let paths: Vec<(&str, u64, bool)> = list.entries.iter().map(|e| (e.path.as_str(), e.size, e.folder)).collect();
        assert_eq!(paths, [("a.txt", 5, false), ("folder", 0, true), ("folder/sub", 0, true), ("folder/sub/b", 10, false)]);
        assert!(files.read(7, list.transfer, 3, 4, 3));
        assert!(matches!(rx.try_recv(), Ok(UiEvent::FileData { read: 7, data: Some(d) }) if d[..] == b"456"[..]));
        // A file that changed under it: missing.
        std::fs::write(dir.join("a.txt"), b"hi").unwrap();
        assert!(files.read(8, list.transfer, 0, 0, 5));
        assert!(matches!(rx.try_recv(), Ok(UiEvent::FileData { read: 8, data: None })));
        assert!(!files.read(9, list.transfer, 1, 0, 1), "a folder isn't read");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
