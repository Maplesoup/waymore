//! The transfers folder (draft 47): files pulled from a device for an app's
//! paste, one folder per transfer (`<root>/<job>/`), as the session's files
//! core says ([`pw_files::Store`]). Readable only by the user; a host's own
//! (`<base>/<pid>`), its leftovers from hosts no longer running removed.
//! Nothing is made until the first transfer: a host whose apps never paste
//! a device's files never touches the disk.

use std::{
    io::{Seek, SeekFrom, Write},
    path::{Component, Path, PathBuf},
};

use pw_files::{
    Store,
    offers::Entry,
    serve::{Serve, Served},
};

/// Where hosts and viewers keep transfers: `$XDG_CACHE_HOME/post-wayland/transfers`,
/// else `~/.cache/post-wayland/transfers` (on disk: they may be big); on
/// Windows, `%LOCALAPPDATA%\post-wayland\transfers` unless XDG's is set.
pub fn default_base() -> Option<PathBuf> {
    let home = || std::env::var_os("HOME").map(|h| Path::new(&h).join(".cache"));
    let local = || if cfg!(windows) { std::env::var_os("LOCALAPPDATA").map(PathBuf::from) } else { None };
    std::env::var_os("XDG_CACHE_HOME").map(PathBuf::from).or_else(local).or_else(home).map(|d| d.join("post-wayland").join("transfers"))
}

fn uri_root_for(root: &str, windows: bool) -> Option<String> {
    if !windows {
        return Some(root.to_string());
    }
    let b = root.as_bytes();
    (b.len() > 2 && b[0].is_ascii_alphabetic() && b[1] == b':').then(|| format!("/{}", root.replace('\\', "/")))
}

pub struct TransferDir {
    root: PathBuf,
    /// Where hosts' folders are, whose dead hosts' folders go (None: `root`
    /// was given).
    base: Option<PathBuf>,
    /// Made (and emptied) for the first transfer.
    ready: bool,
}

impl TransferDir {
    /// This host's folder under `base` (`<base>/<pid>`), made empty at the
    /// first transfer, when the folders of hosts no longer running are
    /// removed.
    pub fn for_this_host(base: &Path) -> TransferDir {
        let root = base.join(std::process::id().to_string());
        TransferDir { root, base: Some(base.to_path_buf()), ready: false }
    }

    /// Transfers in `root`, made empty at the first.
    pub fn at(root: PathBuf) -> TransferDir {
        TransferDir { root, base: None, ready: false }
    }

    fn prepare(&mut self) -> std::io::Result<()> {
        if let Some(base) = &self.base {
            create_private(base, true)?;
            for e in std::fs::read_dir(base)?.flatten() {
                let name = e.file_name();
                let pid = name.to_str().and_then(|n| n.parse::<u32>().ok());
                if pid.is_some_and(|p| p != std::process::id() && !running(p)) {
                    let _ = std::fs::remove_dir_all(e.path());
                }
            }
        }
        let _ = std::fs::remove_dir_all(&self.root);
        create_private(&self.root, true)?;
        self.ready = true;
        Ok(())
    }

    /// The folder apps' paths are under.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// [`TransferDir::root`] as `pw_files` takes it, the path its URIs are
    /// made from: on Windows, `C:\a\b` is `/C:/a/b` (so `file:///C:/a/b`).
    /// None if it isn't UTF-8.
    pub fn uri_root(&self) -> Option<String> {
        uri_root_for(self.root.to_str()?, cfg!(windows))
    }

    /// Carries out `op`; a failure is logged (the paste then has what came).
    pub fn apply(&mut self, op: &Store) {
        if !self.ready
            && let Err(e) = self.prepare()
        {
            return tracing::warn!(root = %self.root.display(), error = %e, "no transfers folder");
        }
        if let Err(e) = self.try_apply(op) {
            tracing::warn!(root = %self.root.display(), ?op, error = %e, "a transfer's file");
        }
    }

    fn try_apply(&self, op: &Store) -> std::io::Result<()> {
        match op {
            Store::Folder { job, path } => create_private(&self.path(*job, path)?, false),
            Store::File { job, path, .. } => options().create_new(true).write(true).open(self.path(*job, path)?).map(drop),
            Store::Write { job, path, offset, data } => {
                let mut file = std::fs::OpenOptions::new().write(true).open(self.path(*job, path)?)?;
                file.seek(SeekFrom::Start(*offset))?;
                file.write_all(data)
            }
            Store::Remove { job } => std::fs::remove_dir_all(self.root.join(job.to_string())),
        }
    }

    /// `<root>/<job>/<path>`; a path that isn't plain names (the core
    /// checked it: never expected) is refused.
    fn path(&self, job: u32, path: &str) -> std::io::Result<PathBuf> {
        let mut out = self.root.join(job.to_string());
        if path.is_empty() {
            return Ok(out);
        }
        if !pw_proto::records::file_path(path) {
            return Err(std::io::Error::other("not a file list's path"));
        }
        for part in Path::new(path).components() {
            match part {
                Component::Normal(name) => out.push(name),
                _ => return Err(std::io::Error::other("not a file list's path")),
            }
        }
        Ok(out)
    }
}

/// Walks or reads apps' files for a device (draft 48): the storage port's
/// [`pw_session::ports::HostStore::file_server`]. Run off the session's loop.
pub fn serve(op: Serve) -> Served {
    match op {
        Serve::Walk { request, paths } => {
            let mut count = 0;
            let items = paths
                .iter()
                .map(Path::new)
                .filter_map(|p| {
                    let name = p.file_name()?.to_str()?.to_string();
                    let mut item = Vec::new();
                    walk(p, name, &mut item, &mut count);
                    (!item.is_empty()).then_some(item)
                })
                .collect();
            let fits = count <= pw_proto::records::MAX_FILE_ENTRIES;
            Served::Walked { request, items: if fits { items } else { Vec::new() } }
        }
        Serve::Read { request, local, offset, length } => {
            let read = || -> std::io::Result<Vec<u8>> {
                let mut file = std::fs::File::open(&local)?;
                file.seek(SeekFrom::Start(offset))?;
                let mut data = vec![0; length as usize];
                std::io::Read::read_exact(&mut file, &mut data)?;
                Ok(data)
            };
            Served::Read { request, data: read().ok().map(bytes::Bytes::from) }
        }
    }
}

/// `path` and, if it's a folder, what's in it, named under `name`: plain
/// files and folders only, links to folders not followed (they may loop);
/// past the protocol's entries, `count` says so and the walk stops.
fn walk(path: &Path, name: String, out: &mut Vec<Entry>, count: &mut usize) {
    if *count > pw_proto::records::MAX_FILE_ENTRIES || !pw_proto::records::file_path(&name) {
        return;
    }
    let (Some(local), Ok(link), Ok(meta)) = (path.to_str(), std::fs::symlink_metadata(path), std::fs::metadata(path)) else {
        return;
    };
    if meta.is_dir() && !link.file_type().is_symlink() {
        *count += 1;
        out.push(Entry { path: name.clone(), size: 0, folder: true, local: local.to_string() });
        let Ok(dir) = std::fs::read_dir(path) else { return };
        let mut children: Vec<_> = dir.flatten().collect();
        children.sort_by_key(|c| c.file_name());
        for child in children {
            if let Some(n) = child.file_name().to_str() {
                walk(&child.path(), format!("{name}/{n}"), out, count);
            }
        }
    } else if meta.is_file() {
        *count += 1;
        out.push(Entry { path: name, size: meta.len(), folder: false, local: local.to_string() });
    }
}

fn options() -> std::fs::OpenOptions {
    #[cfg_attr(not(unix), expect(unused_mut))]
    let mut options = std::fs::OpenOptions::new();
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options
}

fn create_private(path: &Path, all: bool) -> std::io::Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(all);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(path)
}

/// Whether host `pid` may be running: on Linux, by /proc; elsewhere it's
/// taken to be, so its folder is kept.
fn running(pid: u32) -> bool {
    !cfg!(target_os = "linux") || Path::new("/proc").join(pid.to_string()).exists()
}

#[cfg(test)]
mod tests {
    use bytes::Bytes;

    use super::*;

    #[test]
    fn a_transfer_is_made_written_and_removed() {
        let base = std::env::temp_dir().join(format!("pwxfer{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        // A dead host's leftovers go (where /proc says it's dead: elsewhere
        // they're kept); this host's folder starts empty.
        std::fs::create_dir_all(base.join("999999999")).unwrap();
        let mut dir = TransferDir::for_this_host(&base);
        assert!(!dir.root().exists(), "nothing made before a transfer");
        dir.prepare().unwrap();
        assert_eq!(base.join("999999999").exists(), !cfg!(target_os = "linux"));
        let folder = |path: &str| Store::Folder { job: 1, path: path.into() };
        let file = |path: &str| Store::File { job: 1, path: path.into(), size: 6 };
        let write = |offset, data: &'static [u8]| Store::Write { job: 1, path: "d/f".into(), offset, data: Bytes::from_static(data) };
        for op in [folder(""), folder("d"), file("d/f"), write(3, b"def"), write(0, b"abc")] {
            dir.try_apply(&op).unwrap();
        }
        assert_eq!(std::fs::read(dir.root().join("1/d/f")).unwrap(), b"abcdef");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = |p: &str| std::fs::metadata(dir.root().join(p)).unwrap().permissions().mode() & 0o777;
            assert_eq!((mode("1"), mode("1/d"), mode("1/d/f")), (0o700, 0o700, 0o600));
        }
        // Never outside its folder, whatever it's told.
        assert!(dir.try_apply(&Store::File { job: 1, path: "../escape".into(), size: 0 }).is_err());
        assert!(dir.try_apply(&Store::File { job: 1, path: "/tmp/escape".into(), size: 0 }).is_err());
        dir.try_apply(&Store::Remove { job: 1 }).unwrap();
        assert!(!dir.root().join("1").exists());
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn windows_roots_are_given_as_uri_paths() {
        assert_eq!(uri_root_for(r"C:\Users\me\transfers\7", true).as_deref(), Some("/C:/Users/me/transfers/7"));
        assert_eq!(uri_root_for(r"\\server\share", true), None);
        assert_eq!(uri_root_for("/home/me/t", false).as_deref(), Some("/home/me/t"));
    }

    #[test]
    fn apps_files_are_walked_and_read_for_a_device() {
        let dir = std::env::temp_dir().join(format!("pwserve{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("d/e")).unwrap();
        std::fs::write(dir.join("a.txt"), b"hello").unwrap();
        std::fs::write(dir.join("d/e/f"), b"0123456789").unwrap();
        let s = |p: &str| dir.join(p).to_str().unwrap().to_string();
        let paths = vec![s("a.txt"), s("d"), s("missing")];
        let Served::Walked { request: 3, items } = serve(Serve::Walk { request: 3, paths }) else { panic!() };
        let got: Vec<Vec<(&str, u64, bool)>> =
            items.iter().map(|i| i.iter().map(|e| (e.path.as_str(), e.size, e.folder)).collect()).collect();
        assert_eq!(got, [vec![("a.txt", 5, false)], vec![("d", 0, true), ("d/e", 0, true), ("d/e/f", 10, false)]]);
        let read = |offset, length| serve(Serve::Read { request: 4, local: s("d/e/f"), offset, length });
        assert_eq!(read(3, 4), Served::Read { request: 4, data: Some(Bytes::from_static(b"3456")) });
        assert_eq!(read(8, 4), Served::Read { request: 4, data: None }, "past its end");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
