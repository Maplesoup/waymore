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

use pw_files::Store;

/// Where hosts keep transfers: `$XDG_CACHE_HOME/post-wayland/transfers`,
/// else `~/.cache/post-wayland/transfers` (on disk: they may be big).
pub fn default_base() -> Option<PathBuf> {
    std::env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| Path::new(&h).join(".cache")))
        .map(|d| d.join("post-wayland").join("transfers"))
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
}
