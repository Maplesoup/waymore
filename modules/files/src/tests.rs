use std::collections::BTreeMap;

use proptest::prelude::*;
use prost::Message as _;
use pw_proto::common::Selection;

use super::*;

type Fx = Effect<u8, char>;

/// A device's files: (path, contents or None for a folder).
fn list(transfer: u32, files: &[(&str, Option<&[u8]>)]) -> Bytes {
    let entries =
        files.iter().map(|(p, c)| FileEntry { path: (*p).into(), size: c.map_or(0, |c| c.len() as u64), folder: c.is_none() }).collect();
    Bytes::from(FileList { transfer, entries }.encode_to_vec())
}

/// The storage port, faked: folders and files by (job, path).
#[derive(Default)]
struct FakeStore {
    folders: Vec<(u32, String)>,
    files: BTreeMap<(u32, String), Vec<u8>>,
}

impl FakeStore {
    fn apply(&mut self, e: &Fx) {
        match e {
            Effect::Store(Store::Folder { job, path }) => {
                if !path.is_empty() {
                    let parent = path.rsplit_once('/').map(|p| p.0.to_string());
                    assert!(parent.is_none_or(|p| self.folders.contains(&(*job, p))), "{path} before its folder");
                }
                self.folders.push((*job, path.clone()));
            }
            Effect::Store(Store::File { job, path, .. }) => {
                assert!(self.folders.contains(&(*job, String::new())), "a file before its job's folder");
                self.files.insert((*job, path.clone()), Vec::new());
            }
            Effect::Store(Store::Write { job, path, offset, data }) => {
                let f = self.files.get_mut(&(*job, path.clone())).expect("written before made");
                let at = *offset as usize;
                if f.len() < at + data.len() {
                    f.resize(at + data.len(), 0);
                }
                f[at..at + data.len()].copy_from_slice(data);
            }
            Effect::Store(Store::Remove { job }) => {
                self.folders.retain(|f| f.0 != *job);
                self.files.retain(|k, _| k.0 != *job);
            }
            _ => {}
        }
    }
}

/// A paste of `files` from device 'd', run until nothing's left to do:
/// reads answered (in the order `order` picks among those out) from the
/// files. The answers the app got.
fn run(files: &[(&str, Option<&[u8]>)], limits: Limits, mut order: impl FnMut(usize) -> usize, store: &mut FakeStore) -> Vec<Fx> {
    let mut core: Files<u8, char> = Files::new("/run/t", limits);
    let mut out = Vec::new();
    core.paste(1, 7, URI_LIST, Selection::Clipboard, 'd', &mut out);
    let Some(Effect::FetchList { request, .. }) = out.pop() else { panic!("no list fetched") };
    core.list(request, Some(list(5, files)), &mut out);
    let mut reads = Vec::new();
    let mut answers = Vec::new();
    loop {
        for e in out.drain(..) {
            store.apply(&e);
            match e {
                Effect::Read { from, read, transfer, entry, offset, length } => {
                    assert_eq!((from, transfer), ('d', 5));
                    reads.push((read, entry, offset, length));
                }
                Effect::Answer { .. } => answers.push(e),
                _ => {}
            }
        }
        assert!(core.reads_out() <= limits.window, "past the window");
        if reads.is_empty() {
            return answers;
        }
        let (read, entry, offset, length) = reads.remove(order(reads.len()) % reads.len());
        let contents = files[entry as usize].1.unwrap();
        let data = Bytes::copy_from_slice(&contents[offset as usize..offset as usize + length as usize]);
        core.data('d', read, Some(data), &mut out);
    }
}

#[test]
fn a_paste_of_files_is_answered_with_their_copies_paths() {
    let mut store = FakeStore::default();
    let big: Vec<u8> = (0..1000u32).map(|i| i as u8).collect();
    let files: &[(&str, Option<&[u8]>)] = &[("a b.txt", Some(b"hello")), ("dir", None), ("dir/big", Some(&big)), ("empty", Some(b""))];
    let limits = Limits { read_bytes: 64, window: 3, ..Limits::default() };
    let answers = run(files, limits, |_| 0, &mut store);
    assert_eq!(
        answers,
        [Effect::Answer {
            to: 1,
            request: 7,
            data: Some(Bytes::from_static(b"file:///run/t/1/a%20b.txt\r\nfile:///run/t/1/dir\r\nfile:///run/t/1/empty\r\n"))
        }]
    );
    assert_eq!(store.files[&(1, "a b.txt".into())], b"hello");
    assert_eq!(store.files[&(1, "dir/big".into())], big);
    assert_eq!(store.files[&(1, "empty".into())], b"");
}

#[test]
fn the_same_copy_pasted_again_is_answered_from_its_folder() {
    let mut core: Files<u8, char> = Files::new("/r", Limits::default());
    let mut out = Vec::new();
    let paste = |core: &mut Files<u8, char>, app, mime, out: &mut Vec<Fx>| {
        core.paste(app, 1, mime, Selection::Clipboard, 'd', out);
        let Some(Effect::FetchList { request, .. }) = out.pop() else { panic!() };
        core.list(request, Some(list(9, &[("x", Some(b"1"))])), out);
    };
    paste(&mut core, 1, URI_LIST, &mut out);
    let read = out.iter().find_map(|e| if let Effect::Read { read, .. } = e { Some(*read) } else { None }).unwrap();
    // Pasted again while it's coming: answered with the first.
    out.clear();
    paste(&mut core, 2, GNOME_COPIED, &mut out);
    assert!(out.is_empty(), "nothing read twice: {out:?}");
    core.data('d', read, Some(Bytes::from_static(b"1")), &mut out);
    let answered: Vec<_> =
        out.iter().filter_map(|e| if let Effect::Answer { to, data, .. } = e { Some((*to, data.clone())) } else { None }).collect();
    assert_eq!(answered, [(1, Some(Bytes::from_static(b"file:///r/1/x\r\n"))), (2, Some(Bytes::from_static(b"copy\nfile:///r/1/x")))]);
    // And after: at once, nothing read.
    out.clear();
    paste(&mut core, 3, URI_LIST, &mut out);
    assert_eq!(out, [Effect::Answer { to: 3, request: 1, data: Some(Bytes::from_static(b"file:///r/1/x\r\n")) }]);
}

#[test]
fn a_file_that_changed_or_a_device_that_went_ends_the_transfer() {
    for how in ["short", "missing", "gone"] {
        let mut core: Files<u8, char> = Files::new("/r", Limits::default());
        let mut out = Vec::new();
        core.paste(1, 4, URI_LIST, Selection::Drag, 'd', &mut out);
        let Some(Effect::FetchList { request, selection: Selection::Drag }) = out.pop() else { panic!() };
        core.list(request, Some(list(1, &[("f", Some(b"abcd"))])), &mut out);
        let read = out.iter().find_map(|e| if let Effect::Read { read, .. } = e { Some(*read) } else { None }).unwrap();
        out.clear();
        match how {
            "short" => core.data('d', read, Some(Bytes::from_static(b"ab")), &mut out),
            "missing" => core.data('d', read, None, &mut out),
            _ => core.device_gone('d', &mut out),
        }
        assert_eq!(out, [Effect::Answer { to: 1, request: 4, data: None }, Effect::Store(Store::Remove { job: 1 })], "{how}");
        assert_eq!(core.jobs(), 0);
    }
}

#[test]
fn lists_that_climb_or_skip_their_folders_or_overflow_are_refused() {
    let refused = |files: &[(&str, Option<&[u8]>)], limits: Limits| {
        let mut core: Files<u8, char> = Files::new("/r", limits);
        let mut out = Vec::new();
        core.paste(1, 2, URI_LIST, Selection::Clipboard, 'd', &mut out);
        let Some(Effect::FetchList { request, .. }) = out.pop() else { panic!() };
        core.list(request, Some(list(1, files)), &mut out);
        out == [Effect::Answer { to: 1, request: 2, data: None }]
    };
    assert!(refused(&[("../etc/passwd", Some(b"x"))], Limits::default()), "climbs");
    assert!(refused(&[("/etc/passwd", Some(b"x"))], Limits::default()), "absolute");
    assert!(refused(&[("dir/f", Some(b"x"))], Limits::default()), "its folder not listed first");
    assert!(refused(&[("f", Some(b"x")), ("f/g", Some(b"y"))], Limits::default()), "a file as a folder");
    assert!(refused(&[("f", Some(&[0; 10]))], Limits { kept_bytes: 9, ..Limits::default() }), "bigger than all that's kept");
}

#[test]
fn finished_transfers_make_room_and_running_ones_are_kept() {
    let limits = Limits { jobs: 2, kept_bytes: 10, ..Limits::default() };
    let mut core: Files<u8, char> = Files::new("/r", limits);
    let mut out = Vec::new();
    let start = |core: &mut Files<u8, char>, transfer, size: usize, out: &mut Vec<Fx>| {
        core.paste(1, transfer, URI_LIST, Selection::Clipboard, 'd', out);
        let Some(Effect::FetchList { request, .. }) = out.pop() else { panic!() };
        core.list(request, Some(list(transfer, &[("f", Some(&vec![0; size]))])), out);
        out.iter().find_map(|e| if let Effect::Read { read, .. } = e { Some(*read) } else { None })
    };
    let first = start(&mut core, 1, 6, &mut out).unwrap();
    core.data('d', first, Some(Bytes::from(vec![0; 6])), &mut out);
    out.clear();
    // 6 kept and 6 more: the first, finished, is removed for it.
    let second = start(&mut core, 2, 6, &mut out).unwrap();
    assert!(out.contains(&Effect::Store(Store::Remove { job: 1 })), "{out:?}");
    out.clear();
    // The second is running: a third that doesn't fit beside it is refused.
    assert_eq!(start(&mut core, 3, 6, &mut out), None);
    assert!(out.contains(&Effect::Answer { to: 1, request: 3, data: None }), "{out:?}");
    core.data('d', second, Some(Bytes::from(vec![0; 6])), &mut out);
    assert_eq!(core.jobs(), 1);
}

#[test]
fn pastes_and_lists_waiting_are_bounded() {
    let limits = Limits { jobs: 2, waiting: 1, ..Limits::default() };
    let mut core: Files<u8, char> = Files::new("/r", limits);
    let mut out = Vec::new();
    for request in 0..3 {
        core.paste(1, request, URI_LIST, Selection::Clipboard, 'd', &mut out);
    }
    assert_eq!(out.iter().filter(|e| matches!(e, Effect::FetchList { .. })).count(), 2);
    assert_eq!(out.last(), Some(&Effect::Answer { to: 1, request: 2, data: None }), "the third refused");
    // An app that went is never answered.
    out.clear();
    let mut core: Files<u8, char> = Files::new("/r", limits);
    core.paste(4, 1, URI_LIST, Selection::Clipboard, 'd', &mut out);
    let Some(Effect::FetchList { request, .. }) = out.pop() else { panic!() };
    core.app_gone(4);
    core.list(request, Some(list(1, &[("f", Some(b""))])), &mut out);
    assert!(!out.iter().any(|e| matches!(e, Effect::Answer { .. })), "{out:?}");
}

proptest! {
    /// Whatever the files, read size, window and order answers come in, the
    /// copies are the files and the app is answered once.
    #[test]
    fn copies_are_the_files_whatever_the_order(
        sizes in proptest::collection::vec(0usize..300, 1..6),
        read_bytes in 1u32..100,
        window in 1usize..5,
        picks in proptest::collection::vec(any::<usize>(), 0..400),
    ) {
        let contents: Vec<Vec<u8>> = sizes.iter().enumerate().map(|(i, &n)| (0..n).map(|b| (b * 7 + i) as u8).collect()).collect();
        let names: Vec<String> = (0..sizes.len()).map(|i| format!("f{i}")).collect();
        let files: Vec<(&str, Option<&[u8]>)> = names.iter().zip(&contents).map(|(n, c)| (n.as_str(), Some(c.as_slice()))).collect();
        let mut store = FakeStore::default();
        let mut picks = picks.into_iter();
        let answers = run(&files, Limits { read_bytes, window, ..Limits::default() }, |_| picks.next().unwrap_or(0), &mut store);
        prop_assert_eq!(answers.len(), 1);
        for (name, c) in names.iter().zip(&contents) {
            prop_assert_eq!(&store.files[&(1, name.clone())], c);
        }
    }
}
