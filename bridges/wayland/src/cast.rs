//! Screen sharing for bridged apps (the bridge's own bus, decided
//! 2026-12-04). A window a bridged app shares through the ScreenCast portal
//! becomes a video source in the bridge's PipeWire: the bridge opens an AP
//! capture for the app (the user picks the window in the host's prompt), and
//! each `CaptureFrame` (packed BGRX, at most 15 a second) is a buffer of the
//! source's. The app reads the source as portal apps do: through the remote
//! `OpenPipeWireRemote` gives it, from the node the portal's `Start` named.
//!
//! The bridge is its PipeWire's session manager, so it also links: an app's
//! video stream (`Stream/Input/Video`) that targets a source here (by node
//! id or serial, as `pipewiresrc path=` and Chromium give it) is linked to it.
//!
//! The sources are pw-cast's (shared with the portal backend). This runs on
//! the PipeWire thread (`audio::manage`).

use std::{collections::HashMap, rc::Rc};

use pipewire as pw;

/// Windows shared at once (Bound: another isn't shared; its app hears the
/// portal session closed).
pub(crate) const CASTS: usize = 16;
/// The sources' node names: this, then the bridge's number for the cast.
pub(crate) const PREFIX: &str = "waymore-cast-";
/// What the bridge tells the PipeWire thread about casts.
pub(crate) enum ToCast {
    /// The shared window's picture (`width` x `height`, packed BGRX): the
    /// cast's source is made with the first.
    Frame { cast: u32, width: u32, height: u32, pixels: bytes::Bytes },
    /// The cast is over: its source goes.
    Close { cast: u32 },
}

/// A shared window's source, named for its cast.
pub(crate) fn source(core: &pw::core::CoreRc, cast: u32, width: u32, height: u32) -> Result<pw_cast::Source, pw::Error> {
    pw_cast::Source::new(core, &format!("{PREFIX}{cast}"), width, height)
}

/// An app's video stream (a reader), and the source it asks for.
pub(crate) struct Reader {
    _node: pw::node::Node,
    _info: pw::node::NodeListener,
    /// The node id or serial it targets, once its properties are in.
    pub(crate) target: Rc<std::cell::Cell<Option<u32>>>,
    /// By its input port: from which source port, and the link. Bound: its ports.
    pub(crate) links: HashMap<u32, (u32, pw::link::Link)>,
}

impl Reader {
    /// Watches reader `node` for the source it targets; `then` runs once that's known.
    pub(crate) fn new(node: pw::node::Node, then: impl Fn() + 'static) -> Reader {
        let target = Rc::new(std::cell::Cell::new(None));
        let info = node
            .add_listener_local()
            .info({
                let target = target.clone();
                move |info| {
                    let Some(props) = info.props() else { return };
                    let asked = props.get("target.object").or_else(|| props.get("node.target")).and_then(|t| t.parse::<u32>().ok());
                    if asked.is_some() && target.get() != asked {
                        target.set(asked);
                        then();
                    }
                }
            })
            .register();
        Reader { _node: node, _info: info, target, links: HashMap::new() }
    }
}

/// The source reader targets: a cast whose node id or serial it names.
pub(crate) fn source_of(casts: &HashMap<u32, pw_cast::Source>, target: u32) -> Option<u32> {
    casts.values().filter_map(|c| c.node).find(|&(id, serial)| id == target || serial == target).map(|(id, _)| id)
}
