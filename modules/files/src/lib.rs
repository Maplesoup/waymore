//! Files' contents carried between the session and devices (drafts 47
//! and 48; docs/design/file-transfer.md): pulled ([`Files`], by the host
//! from a device and by a device from the host), offered ([`offers`]) and
//! served from the session's apps' files ([`serve`]).
//!
//! When an app pastes or drops files a device offered (`text/uri-list`, or
//! GNOME's `x-special/gnome-copied-files`, from a selection the device owns
//! that has a file list), the session reads the device's list
//! ([`Effect::FetchList`]), then pulls the files' bytes from the device in
//! bounded reads ([`Effect::Read`], a few in flight), writing them into a
//! transfer folder ([`Store::Folder`], [`Store::File`], [`Store::Write`])
//! under `root/<job>/`; once all have come, the app is answered with that
//! folder's paths ([`Effect::Answer`]). A list read again (another paste of
//! the same copy) is answered from the folder already filled.
//!
//! Pure: parties are ids, reads are numbered here, and what to do comes out
//! as [`Effect`]s for the session and its storage port to carry out.

use bytes::Bytes;
use pw_proto::common::{FileEntry, FileList};

pub mod offers;
pub mod serve;

/// The types a paste of files is answered in.
pub const URI_LIST: &str = "text/uri-list";
pub const GNOME_COPIED: &str = "x-special/gnome-copied-files";

/// Whether an app reading `mime` wants files.
pub fn wants_files(mime: &str) -> bool {
    mime == URI_LIST || mime == GNOME_COPIED
}

/// What the core holds at most (bounded state), and how it reads.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limits {
    /// Transfers kept (finished ones stay, so a second paste needs none):
    /// past it the oldest finished one is removed; if none has finished, a
    /// new transfer is refused (its readers answered missing).
    pub jobs: usize,
    /// Bytes kept in all transfers' folders; past it the oldest finished
    /// ones are removed, and a transfer that still doesn't fit is refused.
    pub kept_bytes: u64,
    /// Reads in flight per transfer, each at most `read_bytes`.
    pub window: usize,
    pub read_bytes: u32,
    /// Pastes waiting on one transfer or one list; past it, answered missing.
    pub waiting: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self { jobs: 16, kept_bytes: 8 << 30, window: 8, read_bytes: pw_proto::records::CLIPBOARD_PART as u32, waiting: 16 }
    }
}

/// What the session and its storage must do.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Effect<A, V> {
    /// Read the selection's file list as the session (its broker's
    /// `Party::Host`), answering [`Files::list`] with `request`.
    FetchList { request: u32, selection: pw_proto::common::Selection },
    /// Ask the device for bytes of a file it offered.
    Read { from: V, read: u32, transfer: u32, entry: u32, offset: u64, length: u32 },
    /// For the storage port.
    Store(Store),
    /// Answer an app's paste (`request` is the app's; None: missing).
    Answer { to: A, request: u32, data: Option<Bytes> },
}

/// What the storage port does, in transfer `job`'s folder under the root;
/// paths are relative and checked (`pw_proto::records::file_path`), and
/// folders come before what's in them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Store {
    /// Make the folder `path`; `""` is the job's folder itself, made first.
    Folder { job: u32, path: String },
    /// Make the file `path`, empty, `size` bytes to come.
    File { job: u32, path: String, size: u64 },
    /// Write `data` at `offset` of the file `path`.
    Write { job: u32, path: String, offset: u64, data: Bytes },
    /// Remove the job's folder and everything in it.
    Remove { job: u32 },
}

/// A paste waiting: the app, its request and the type it asked.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Reader<A> {
    app: A,
    request: u32,
    gnome: bool,
}

/// A list being read for pastes.
struct Listing<A, V> {
    request: u32,
    from: V,
    /// Bound: `limits.waiting`.
    readers: Vec<Reader<A>>,
}

struct Job<A, V> {
    id: u32,
    from: V,
    transfer: u32,
    /// Bound: MAX_FILE_ENTRIES, checked as the list decodes.
    entries: Vec<FileEntry>,
    total: u64,
    /// The next bytes to ask for: an entry and an offset in it.
    next: (usize, u64),
    /// Reads out: (read, entry, offset, length).
    /// Bound: `limits.window`.
    out: Vec<(u32, usize, u64, u32)>,
    /// Bound: `limits.waiting`; answered when the job ends.
    readers: Vec<Reader<A>>,
    done: bool,
}

pub struct Files<A, V> {
    limits: Limits,
    /// The transfers' folder, absolute, as the storage port has it: the
    /// paths apps are given are under it.
    root: String,
    /// Bound: `limits.jobs`.
    jobs: Vec<Job<A, V>>,
    /// Bound: `limits.jobs` lists read at once; another paste is answered
    /// missing.
    listings: Vec<Listing<A, V>>,
    last_job: u32,
    last_read: u32,
    last_list: u32,
}

impl<A: Copy + PartialEq, V: Copy + PartialEq> Files<A, V> {
    /// Transfers in folders under `root` (absolute, no trailing `/`).
    pub fn new(root: impl Into<String>, limits: Limits) -> Self {
        Self {
            limits,
            root: root.into(),
            jobs: Vec::with_capacity(limits.jobs),
            listings: Vec::with_capacity(limits.jobs),
            last_job: 0,
            last_read: 0,
            last_list: 0,
        }
    }

    /// `app` pastes `mime` (one [`wants_files`] takes) from `selection`,
    /// which device `from` owns with a file list: the list is read.
    pub fn paste(
        &mut self,
        app: A,
        request: u32,
        mime: &str,
        selection: pw_proto::common::Selection,
        from: V,
        out: &mut Vec<Effect<A, V>>,
    ) {
        let reader = Reader { app, request, gnome: mime == GNOME_COPIED };
        if self.listings.len() >= self.limits.jobs {
            return out.push(Effect::Answer { to: app, request, data: None });
        }
        self.last_list = self.last_list.wrapping_add(1);
        let request = self.last_list;
        self.listings.push(Listing { request, from, readers: vec![reader] });
        out.push(Effect::FetchList { request, selection });
    }

    /// The device's list for [`Effect::FetchList`] `request` (None: it
    /// couldn't give one): its files are pulled, or found already pulled.
    pub fn list(&mut self, request: u32, data: Option<Bytes>, out: &mut Vec<Effect<A, V>>) {
        let Some(at) = self.listings.iter().position(|l| l.request == request) else { return };
        let Listing { from, readers, .. } = self.listings.remove(at);
        let Some(list) = data.and_then(|d| pw_proto::records::file_list(&d).ok()) else {
            return answer_all(&readers, None, out);
        };
        // The same copy pasted again: its transfer, done or under way.
        if let Some(job) = self.jobs.iter_mut().find(|j| j.from == from && j.transfer == list.transfer && j.entries == list.entries) {
            if job.done {
                let (uris, gnome) = answers(&self.root, job);
                for r in readers {
                    out.push(Effect::Answer {
                        to: r.app,
                        request: r.request,
                        data: Some(if r.gnome { gnome.clone() } else { uris.clone() }),
                    });
                }
            } else {
                for r in readers {
                    if job.readers.len() < self.limits.waiting {
                        job.readers.push(r);
                    } else {
                        out.push(Effect::Answer { to: r.app, request: r.request, data: None });
                    }
                }
            }
            return;
        }
        self.start(from, list, readers, out);
    }

    /// A new transfer, if it fits: older finished ones make room.
    fn start(&mut self, from: V, list: FileList, readers: Vec<Reader<A>>, out: &mut Vec<Effect<A, V>>) {
        // A file in a folder the list doesn't have first is refused (the
        // folder would be made by a write, unchecked).
        let mut folders: Vec<&str> = Vec::new();
        for e in &list.entries {
            let parent_listed = e.path.rsplit_once('/').is_none_or(|(parent, _)| folders.contains(&parent));
            if !parent_listed {
                return answer_all(&readers, None, out);
            }
            if e.folder {
                folders.push(&e.path);
            }
        }
        let total: u64 = list.entries.iter().filter(|e| !e.folder).map(|e| e.size).fold(0, u64::saturating_add);
        let kept = |jobs: &[Job<A, V>]| jobs.iter().map(|j| j.total).fold(0, u64::saturating_add);
        while self.jobs.len() >= self.limits.jobs || kept(&self.jobs).saturating_add(total) > self.limits.kept_bytes {
            let Some(oldest) = self.jobs.iter().position(|j| j.done) else { break };
            let gone = self.jobs.remove(oldest);
            out.push(Effect::Store(Store::Remove { job: gone.id }));
        }
        if self.jobs.len() >= self.limits.jobs || kept(&self.jobs).saturating_add(total) > self.limits.kept_bytes {
            return answer_all(&readers, None, out);
        }
        self.last_job = self.last_job.wrapping_add(1);
        let id = self.last_job;
        out.push(Effect::Store(Store::Folder { job: id, path: String::new() }));
        for e in &list.entries {
            out.push(match e.folder {
                true => Effect::Store(Store::Folder { job: id, path: e.path.clone() }),
                false => Effect::Store(Store::File { job: id, path: e.path.clone(), size: e.size }),
            });
        }
        let job =
            Job { id, from, transfer: list.transfer, entries: list.entries, total, next: (0, 0), out: Vec::new(), readers, done: false };
        self.jobs.push(job);
        let at = self.jobs.len() - 1;
        self.pump(at, out);
    }

    /// Asks for more of job `at`, up to the window; ends it when all came.
    fn pump(&mut self, at: usize, out: &mut Vec<Effect<A, V>>) {
        let limits = self.limits;
        let job = &mut self.jobs[at];
        while job.out.len() < limits.window {
            let (entry, offset) = job.next;
            let Some(e) = job.entries.get(entry) else { break };
            if e.folder || offset >= e.size {
                job.next = (entry + 1, 0);
                continue;
            }
            let length = (e.size - offset).min(u64::from(limits.read_bytes)) as u32;
            self.last_read = self.last_read.wrapping_add(1);
            let read = self.last_read;
            job.out.push((read, entry, offset, length));
            job.next = (entry, offset + u64::from(length));
            out.push(Effect::Read { from: job.from, read, transfer: job.transfer, entry: entry as u32, offset, length });
        }
        if job.out.is_empty() && job.next.0 >= job.entries.len() {
            job.done = true;
            let (uris, gnome) = answers(&self.root, job);
            for r in job.readers.drain(..) {
                out.push(Effect::Answer { to: r.app, request: r.request, data: Some(if r.gnome { gnome.clone() } else { uris.clone() }) });
            }
        }
    }

    /// The device's answer to [`Effect::Read`] `read`: written, and more
    /// asked for. Bytes other than asked (the file changed) or none end
    /// the transfer: its folder goes and its pastes get nothing.
    pub fn data(&mut self, from: V, read: u32, data: Option<Bytes>, out: &mut Vec<Effect<A, V>>) {
        let Some(at) = self.jobs.iter().position(|j| j.from == from && j.out.iter().any(|o| o.0 == read)) else { return };
        let job = &mut self.jobs[at];
        let i = job.out.iter().position(|o| o.0 == read).expect("found above");
        let (_, entry, offset, length) = job.out.remove(i);
        match data.filter(|d| d.len() == length as usize) {
            Some(data) => {
                out.push(Effect::Store(Store::Write { job: job.id, path: job.entries[entry].path.clone(), offset, data }));
                self.pump(at, out);
            }
            None => self.fail(at, out),
        }
    }

    /// The device went: its transfers under way end with nothing.
    pub fn device_gone(&mut self, from: V, out: &mut Vec<Effect<A, V>>) {
        while let Some(at) = self.jobs.iter().position(|j| j.from == from && !j.done) {
            self.fail(at, out);
        }
        for l in self.listings.iter().filter(|l| l.from == from) {
            answer_all(&l.readers, None, out);
        }
        self.listings.retain(|l| l.from != from);
    }

    /// An app went: its pastes are forgotten (the transfers go on).
    pub fn app_gone(&mut self, app: A) {
        for j in &mut self.jobs {
            j.readers.retain(|r| r.app != app);
        }
        for l in &mut self.listings {
            l.readers.retain(|r| r.app != app);
        }
    }

    fn fail(&mut self, at: usize, out: &mut Vec<Effect<A, V>>) {
        let job = self.jobs.remove(at);
        answer_all(&job.readers, None, out);
        out.push(Effect::Store(Store::Remove { job: job.id }));
    }

    /// Transfers kept now, and reads out in all.
    pub fn jobs(&self) -> usize {
        self.jobs.len()
    }

    pub fn reads_out(&self) -> usize {
        self.jobs.iter().map(|j| j.out.len()).sum()
    }
}

fn answer_all<A: Copy, V>(readers: &[Reader<A>], data: Option<Bytes>, out: &mut Vec<Effect<A, V>>) {
    for r in readers {
        out.push(Effect::Answer { to: r.app, request: r.request, data: data.clone() });
    }
}

/// A job's top-level entries as `text/uri-list` and as GNOME's copied files.
fn answers<A, V>(root: &str, job: &Job<A, V>) -> (Bytes, Bytes) {
    let mut uris = String::new();
    let mut gnome = String::from("copy");
    for e in job.entries.iter().filter(|e| !e.path.contains('/')) {
        let uri = file_uri(&format!("{root}/{}/{}", job.id, e.path));
        uris.push_str(&uri);
        uris.push_str("\r\n");
        gnome.push('\n');
        gnome.push_str(&uri);
    }
    (Bytes::from(uris), Bytes::from(gnome))
}

/// `path` as a `file://` URI: bytes outside RFC 3986's unreserved set (and
/// `/`) percent-encoded.
pub fn file_uri(path: &str) -> String {
    let mut out = String::from("file://");
    for &b in path.as_bytes() {
        if b.is_ascii_alphanumeric() || b"-._~/".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

#[cfg(test)]
mod tests;
