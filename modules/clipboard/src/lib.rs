//! The session's clipboard broker (decision 27, docs/design/protocol-questions.md).
//!
//! Each selection (the clipboard, and the primary selection) has an owner:
//! an app that copied, or the driving viewer's device. When an app copies,
//! the broker asks it at once for its first few types, up to a size cap, and
//! keeps the copies: the selection outlives the app. Bigger or later types are
//! fetched when someone pastes, while the owner is still there. A selection
//! marked sensitive (a password manager's) is never offered to devices, and
//! goes when its app does.
//!
//! The drag selection (draft 33) is the third: what a drag carries. It's
//! offered by whoever started the drag ([`Clipboard::offer_drag`]), told to
//! nobody (the drag protocol carries its types), never fetched eagerly or
//! kept, read only while the drag lasts, and gone when it ends
//! ([`Clipboard::end_drag`]).
//!
//! Pure: parties are ids, requests are numbered by the broker, and what to
//! send comes out as [`Effect`]s for the session to deliver.

use std::collections::BTreeMap;

use bytes::Bytes;

/// Types copied eagerly per offer, and the most bytes kept per type.
pub const EAGER_TYPES: usize = 4;
pub const MAX_BYTES: usize = 16 << 20;
/// Fetches out to owners, and pastes waiting on each, at most.
pub const MAX_PENDING: usize = 64;
/// The most bytes kept per selection, all types together.
pub const MAX_KEPT: usize = 32 << 20;

/// What the broker holds at most (bounded state). Past a limit: data too
/// big to keep is passed to the waiting readers but not kept; a fetch or a
/// waiting paste past its limit isn't made, and the reader gets nothing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ClipboardLimits {
    /// Types fetched as soon as they're offered.
    pub eager_types: usize,
    /// Bytes of one type kept.
    pub type_bytes: usize,
    /// Bytes kept per selection, all types together.
    pub kept_bytes: usize,
    /// Fetches out to owners at once.
    pub fetches: usize,
    /// Pastes waiting on one fetch.
    pub waiting: usize,
}

impl Default for ClipboardLimits {
    fn default() -> Self {
        Self { eager_types: EAGER_TYPES, type_bytes: MAX_BYTES, kept_bytes: MAX_KEPT, fetches: MAX_PENDING, waiting: MAX_PENDING }
    }
}

/// Who holds or wants a selection.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Party<A, V> {
    App(A),
    Viewer(V),
    /// The session itself, reading (a device's file list, draft 47); it
    /// never owns a selection or hears of offers.
    Host,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Selection {
    Clipboard,
    Primary,
    Drag,
}

/// What the session must send.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Effect<A, V> {
    /// Ask the owner for a type it offered (`request` is the broker's).
    Fetch { from: Party<A, V>, request: u32, selection: Selection, mime: String },
    /// Tell a party the selection now has these types.
    Offered { to: Party<A, V>, selection: Selection, types: Vec<String> },
    /// Answer a paste (`request` is the reader's; None: no such type).
    Contents { to: Party<A, V>, request: u32, data: Option<Bytes> },
}

/// What an owner offers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Offer {
    pub selection: Selection,
    /// Bound: MAX_CLIPBOARD_TYPES, checked on decode (more is a protocol error).
    pub types: Vec<String>,
    /// Never offered to devices, gone with its app.
    pub sensitive: bool,
}

struct Held<A, V> {
    owner: Party<A, V>,
    /// The owner is still there to ask.
    live: bool,
    /// Bound: the offer's types: MAX_CLIPBOARD_TYPES.
    types: Vec<String>,
    sensitive: bool,
    /// Bound: `limits.kept_bytes` in all, each at most `limits.type_bytes`; a copy past either isn't kept (later pastes ask the owner).
    copies: BTreeMap<String, Bytes>,
}

/// A fetch out to an owner: which selection and type, and the pastes waiting on it.
struct Fetch<A, V> {
    owner: Party<A, V>,
    selection: Selection,
    mime: String,
    /// Bound: `limits.waiting` pastes; another is answered empty at once.
    waiting: Vec<(Party<A, V>, u32)>,
}

pub struct Clipboard<A, V> {
    limits: ClipboardLimits,
    /// Bound: one per Selection (three).
    held: BTreeMap<Selection, Held<A, V>>,
    /// Bound: `limits.fetches`; past it, a paste is answered empty and eager fetches stop.
    fetches: BTreeMap<u32, Fetch<A, V>>,
    last_request: u32,
}

impl<A, V> Default for Clipboard<A, V> {
    fn default() -> Self {
        Self::with_limits(ClipboardLimits::default())
    }
}

impl<A, V> Clipboard<A, V> {
    pub fn with_limits(limits: ClipboardLimits) -> Self {
        Self { limits, held: BTreeMap::new(), fetches: BTreeMap::new(), last_request: 0 }
    }
}

impl<A: Copy + Ord, V: Copy + Ord> Clipboard<A, V> {
    /// `owner` copied: it offers types for a selection. `apps` and `device`
    /// (the driving viewer, if any) hear of it; the owner is asked for its
    /// first types at once.
    pub fn offer(&mut self, owner: Party<A, V>, offer: Offer, apps: &[A], device: Option<V>, out: &mut Vec<Effect<A, V>>) {
        let Offer { selection, types, sensitive } = offer;
        // Fetches for the old selection answer nobody now.
        self.fetches.retain(|_, f| f.selection != selection || !f.waiting.is_empty());
        for mime in types.iter().take(self.limits.eager_types) {
            if self.fetches.len() >= self.limits.fetches {
                break;
            }
            self.last_request += 1;
            self.fetches.insert(self.last_request, Fetch { owner, selection, mime: mime.clone(), waiting: Vec::new() });
            out.push(Effect::Fetch { from: owner, request: self.last_request, selection, mime: mime.clone() });
        }
        for &app in apps.iter().filter(|&&a| Party::App(a) != owner) {
            out.push(Effect::Offered { to: Party::App(app), selection, types: types.clone() });
        }
        if let Some(v) = device.filter(|&v| !sensitive && Party::Viewer(v) != owner) {
            out.push(Effect::Offered { to: Party::Viewer(v), selection, types: types.clone() });
        }
        self.held.insert(selection, Held { owner, live: true, types, sensitive, copies: BTreeMap::new() });
    }

    /// The owner answered fetch `request`.
    pub fn data(&mut self, from: Party<A, V>, request: u32, data: Option<Bytes>, out: &mut Vec<Effect<A, V>>) {
        let Some(fetch) = self.fetches.remove(&request).filter(|f| f.owner == from) else { return };
        let data = data.filter(|d| d.len() <= self.limits.type_bytes);
        if let (Some(d), Some(held)) = (&data, self.held.get_mut(&fetch.selection))
            && held.owner == from
            && fetch.selection != Selection::Drag
        {
            let kept: usize = held.copies.iter().filter(|(m, _)| **m != fetch.mime).map(|(_, c)| c.len()).sum();
            if kept + d.len() <= self.limits.kept_bytes {
                held.copies.insert(fetch.mime.clone(), d.clone());
            }
        }
        for (to, req) in fetch.waiting {
            out.push(Effect::Contents { to, request: req, data: data.clone() });
        }
    }

    /// `reader` pastes the selection as `mime` (a device may read only when
    /// it's the driving viewer's, and never a sensitive selection).
    pub fn read(&mut self, reader: Party<A, V>, request: u32, selection: Selection, mime: String, out: &mut Vec<Effect<A, V>>) {
        let missing = Effect::Contents { to: reader, request, data: None };
        let Some(held) = self.held.get(&selection) else { return out.push(missing) };
        if held.sensitive && matches!(reader, Party::Viewer(_)) || !held.types.contains(&mime) {
            return out.push(missing);
        }
        if let Some(d) = held.copies.get(&mime) {
            return out.push(Effect::Contents { to: reader, request, data: Some(d.clone()) });
        }
        // Being fetched already: wait for it.
        if let Some(f) = self.fetches.values_mut().find(|f| f.selection == selection && f.mime == mime && f.owner == held.owner) {
            if f.waiting.len() < self.limits.waiting {
                f.waiting.push((reader, request));
            } else {
                out.push(missing);
            }
            return;
        }
        if !held.live || self.fetches.len() >= self.limits.fetches {
            return out.push(missing);
        }
        self.last_request += 1;
        let owner = held.owner;
        self.fetches.insert(self.last_request, Fetch { owner, selection, mime: mime.clone(), waiting: vec![(reader, request)] });
        out.push(Effect::Fetch { from: owner, request: self.last_request, selection, mime });
    }

    /// A party left: its selections stay with what was copied (sensitive
    /// ones go), pastes waiting on it get nothing, its own pastes are dropped.
    pub fn gone(&mut self, party: Party<A, V>, out: &mut Vec<Effect<A, V>>) {
        self.held.retain(|_, h| !(h.owner == party && h.sensitive));
        for h in self.held.values_mut().filter(|h| h.owner == party) {
            h.live = false;
            h.types.retain(|t| h.copies.contains_key(t));
        }
        let gone: Vec<u32> = self.fetches.iter().filter(|(_, f)| f.owner == party).map(|(&r, _)| r).collect();
        for r in gone {
            let f = self.fetches.remove(&r).expect("listed");
            for (to, req) in f.waiting.into_iter().filter(|(to, _)| *to != party) {
                out.push(Effect::Contents { to, request: req, data: None });
            }
        }
        for f in self.fetches.values_mut() {
            f.waiting.retain(|(to, _)| *to != party);
        }
    }

    /// A viewer started driving: its device gets the session's selections
    /// (sensitive ones excepted).
    pub fn new_device(&self, device: V, out: &mut Vec<Effect<A, V>>) {
        let shown = |(s, h): &(&Selection, &Held<A, V>)| **s != Selection::Drag && !h.sensitive && h.owner != Party::Viewer(device);
        for (&selection, h) in self.held.iter().filter(shown) {
            out.push(Effect::Offered { to: Party::Viewer(device), selection, types: h.types.clone() });
        }
    }

    /// A drag started: `owner` offers these types for the drop to read.
    /// Nobody is told (the drag protocol carries them) and nothing is
    /// fetched until the drop reads it.
    pub fn offer_drag(&mut self, owner: Party<A, V>, types: Vec<String>, out: &mut Vec<Effect<A, V>>) {
        self.end_drag(out);
        self.held.insert(Selection::Drag, Held { owner, live: true, types, sensitive: false, copies: BTreeMap::new() });
    }

    /// The drag ended: its selection goes, and reads still waiting get nothing.
    pub fn end_drag(&mut self, out: &mut Vec<Effect<A, V>>) {
        self.held.remove(&Selection::Drag);
        let ended: Vec<u32> = self.fetches.iter().filter(|(_, f)| f.selection == Selection::Drag).map(|(&r, _)| r).collect();
        for r in ended {
            for (to, request) in self.fetches.remove(&r).expect("listed").waiting {
                out.push(Effect::Contents { to, request, data: None });
            }
        }
    }

    /// Who owns a selection now, if anyone.
    pub fn owner(&self, selection: Selection) -> Option<Party<A, V>> {
        self.held.get(&selection).map(|h| h.owner)
    }

    /// The types a selection has now.
    pub fn types(&self, selection: Selection) -> &[String] {
        self.held.get(&selection).map_or(&[], |h| &h.types)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    type C = Clipboard<u32, u32>;
    const TEXT: &str = "text/plain";

    fn types() -> Vec<String> {
        vec![TEXT.into(), "text/html".into()]
    }

    #[test]
    fn a_drag_is_read_from_its_owner_while_it_lasts_and_never_kept() {
        let (mut c, mut out) = (C::default(), Vec::new());
        c.offer_drag(Party::App(1), types(), &mut out);
        assert!(out.is_empty(), "nobody told, nothing fetched");
        c.read(Party::App(2), 5, Selection::Drag, TEXT.into(), &mut out);
        let [Effect::Fetch { from: Party::App(1), request, selection: Selection::Drag, .. }] = out[..] else { panic!("{out:?}") };
        out.clear();
        c.data(Party::App(1), request, Some(Bytes::from_static(b"dragged")), &mut out);
        assert_eq!(out, [Effect::Contents { to: Party::App(2), request: 5, data: Some(Bytes::from_static(b"dragged")) }]);
        out.clear();
        // Not kept: a second read asks the owner again.
        c.read(Party::App(2), 6, Selection::Drag, TEXT.into(), &mut out);
        assert!(matches!(out[..], [Effect::Fetch { .. }]));
        out.clear();
        // A device starting to drive isn't offered it; ending answers the waiting read.
        c.new_device(9, &mut out);
        assert!(out.is_empty());
        c.end_drag(&mut out);
        assert_eq!(out, [Effect::Contents { to: Party::App(2), request: 6, data: None }]);
        assert!(c.types(Selection::Drag).is_empty());
        out.clear();
        c.read(Party::App(2), 7, Selection::Drag, TEXT.into(), &mut out);
        assert_eq!(out, [Effect::Contents { to: Party::App(2), request: 7, data: None }], "nothing after it ends");
    }

    #[test]
    fn a_copy_is_fetched_at_once_and_outlives_its_app() {
        let (mut c, mut out) = (C::default(), Vec::new());
        c.offer(Party::App(1), Offer { selection: Selection::Clipboard, types: types(), sensitive: false }, &[1, 2], Some(9), &mut out);
        let fetches: Vec<u32> =
            out.iter().filter_map(|e| if let Effect::Fetch { request, .. } = e { Some(*request) } else { None }).collect();
        assert_eq!(fetches.len(), 2, "both types fetched eagerly");
        assert!(out.contains(&Effect::Offered { to: Party::App(2), selection: Selection::Clipboard, types: types() }));
        assert!(out.contains(&Effect::Offered { to: Party::Viewer(9), selection: Selection::Clipboard, types: types() }));
        assert!(!out.iter().any(|e| matches!(e, Effect::Offered { to: Party::App(1), .. })), "not to the owner");
        out.clear();
        c.data(Party::App(1), fetches[0], Some(Bytes::from_static(b"hi")), &mut out);
        c.gone(Party::App(1), &mut out);
        c.read(Party::App(2), 7, Selection::Clipboard, TEXT.into(), &mut out);
        assert_eq!(out, [Effect::Contents { to: Party::App(2), request: 7, data: Some(Bytes::from_static(b"hi")) }]);
        assert_eq!(c.types(Selection::Clipboard), [TEXT.to_string()], "the uncopied type left with its app");
    }

    #[test]
    fn a_later_type_is_fetched_when_pasted_and_waiting_pastes_share_it() {
        let (mut c, mut out) = (C::default(), Vec::new());
        let many: Vec<String> = (0..6).map(|i| format!("x/{i}")).collect();
        c.offer(Party::App(1), Offer { selection: Selection::Primary, types: many, sensitive: false }, &[1, 2, 3], None, &mut out);
        out.clear();
        c.read(Party::App(2), 1, Selection::Primary, "x/5".into(), &mut out);
        let Effect::Fetch { request, .. } = out[0] else { panic!("{out:?}") };
        c.read(Party::App(3), 2, Selection::Primary, "x/5".into(), &mut out);
        assert_eq!(out.len(), 1, "the second paste waits on the same fetch");
        out.clear();
        c.data(Party::App(1), request, Some(Bytes::from_static(b"5")), &mut out);
        assert_eq!(out.len(), 2);
        c.read(Party::App(2), 3, Selection::Primary, "nope".into(), &mut out);
        assert_eq!(out.last(), Some(&Effect::Contents { to: Party::App(2), request: 3, data: None }));
    }

    fn fetches(out: &[Effect<u32, u32>]) -> Vec<(u32, String)> {
        out.iter().filter_map(|e| if let Effect::Fetch { request, mime, .. } = e { Some((*request, mime.clone())) } else { None }).collect()
    }

    #[test]
    fn copies_kept_per_selection_have_a_byte_budget() {
        let limits = ClipboardLimits { type_bytes: 10, kept_bytes: 15, ..ClipboardLimits::default() };
        let (mut c, mut out) = (C::with_limits(limits), Vec::new());
        let three: Vec<String> = (0..3).map(|i| format!("x/{i}")).collect();
        c.offer(Party::App(1), Offer { selection: Selection::Clipboard, types: three, sensitive: false }, &[1, 2], None, &mut out);
        let f = fetches(&out);
        out.clear();
        c.data(Party::App(1), f[0].0, Some(Bytes::from_static(b"0123456789")), &mut out);
        c.data(Party::App(1), f[1].0, Some(Bytes::from_static(b"01234567")), &mut out);
        c.data(Party::App(1), f[2].0, Some(Bytes::from_static(b"0123456789a")), &mut out);
        c.gone(Party::App(1), &mut out);
        // 10 bytes kept; 8 more would pass 15; 11 is over a type's 10.
        assert_eq!(c.types(Selection::Clipboard), ["x/0".to_string()]);
    }

    #[test]
    fn an_owner_that_never_answers_cannot_grow_the_fetches() {
        let limits = ClipboardLimits { fetches: 3, ..ClipboardLimits::default() };
        let (mut c, mut out) = (C::with_limits(limits), Vec::new());
        // Offer a type, paste it (the fetch now has a waiter and outlives
        // the next offer), offer another, and so on, never answering.
        for i in 0..10u32 {
            let mime = format!("x/{i}");
            c.offer(
                Party::App(1),
                Offer { selection: Selection::Clipboard, types: vec![mime.clone()], sensitive: false },
                &[1, 2],
                None,
                &mut out,
            );
            c.read(Party::App(2), i, Selection::Clipboard, mime, &mut out);
        }
        assert!(c.fetches.len() <= 3, "{} fetches", c.fetches.len());
        // Pastes past the limit are answered at once with nothing.
        assert!(out.iter().any(|e| matches!(e, Effect::Contents { to: Party::App(2), data: None, .. })));
    }

    #[test]
    fn sensitive_selections_stay_in_and_go_with_their_app() {
        let (mut c, mut out) = (C::default(), Vec::new());
        c.offer(Party::App(1), Offer { selection: Selection::Clipboard, types: types(), sensitive: true }, &[1, 2], Some(9), &mut out);
        assert!(!out.iter().any(|e| matches!(e, Effect::Offered { to: Party::Viewer(_), .. })), "never offered to a device");
        out.clear();
        c.read(Party::Viewer(9), 1, Selection::Clipboard, TEXT.into(), &mut out);
        assert_eq!(out, [Effect::Contents { to: Party::Viewer(9), request: 1, data: None }]);
        c.gone(Party::App(1), &mut out);
        assert!(c.types(Selection::Clipboard).is_empty(), "gone with its app");
    }

    #[test]
    fn an_owner_leaving_answers_the_pastes_waiting_on_it() {
        let (mut c, mut out) = (C::default(), Vec::new());
        c.offer(
            Party::Viewer(9),
            Offer { selection: Selection::Clipboard, types: vec![TEXT.into()], sensitive: false },
            &[1],
            Some(9),
            &mut out,
        );
        out.clear();
        c.read(Party::App(1), 4, Selection::Clipboard, TEXT.into(), &mut out);
        assert!(out.is_empty(), "waiting on the eager fetch");
        c.gone(Party::Viewer(9), &mut out);
        assert_eq!(out, [Effect::Contents { to: Party::App(1), request: 4, data: None }]);
    }
}
