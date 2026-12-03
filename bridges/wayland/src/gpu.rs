//! GPU buffers (linux-dmabuf, AP draft 11), offered to clients only when the
//! host reads them: the layouts its Welcome lists for BGRX, on the render
//! node it reads them on. A client's dmabuf then goes to the host as it is
//! (its planes' descriptors beside an AddBuffer) and the host reads the
//! damaged rectangles on the GPU, so GPU-rendered apps (browsers, games, GTK
//! 4) keep the GPU on and nothing here touches their pixels.
//!
//! ARGB buffers are shared as BGRX, as shared memory's are: the bridge
//! doesn't show windows translucent yet.

use pw_libap::{GpuBuffer, GpuFormat, GpuPlane, MAX_GPU_PLANES};
use pw_proto::common::PixelFormat;
use smithay::{
    backend::allocator::{Buffer, Format, Fourcc, Modifier, dmabuf::Dmabuf},
    reexports::wayland_server::DisplayHandle,
    wayland::dmabuf::{DmabufFeedbackBuilder, DmabufGlobal, DmabufState},
};
use tracing::{info, warn};

/// The render node clients should draw on: `$PW_RENDER_NODE`, else the first
/// `/dev/dri/renderD*` (the rule the host's reader uses,
/// `pw_ap_socket::render_node`).
fn render_node() -> Option<std::path::PathBuf> {
    if let Some(node) = std::env::var_os("PW_RENDER_NODE") {
        return Some(node.into());
    }
    let mut nodes: Vec<_> = std::fs::read_dir("/dev/dri")
        .ok()?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.starts_with("renderD")))
        .collect();
    nodes.sort();
    nodes.into_iter().next()
}

/// linux-dmabuf's state, and the layouts the host reads.
pub struct Gpu {
    pub state: DmabufState,
    /// Kept so the global stays.
    _global: Option<DmabufGlobal>,
    /// The host's BGRX layouts (Bound: MAX_GPU_LAYOUTS, the Welcome's limit).
    layouts: Vec<u64>,
}

impl Gpu {
    /// Offers linux-dmabuf if the host reads GPU buffers (else nothing:
    /// clients share memory).
    pub fn offer(dh: &DisplayHandle, host: &[GpuFormat]) -> Gpu {
        let mut state = DmabufState::new();
        let layouts = host.iter().find(|f| f.format == PixelFormat::Bgrx8888).map(|f| f.layouts.clone()).unwrap_or_default();
        let node = render_node();
        let device = node.as_ref().and_then(|n| std::fs::metadata(n).ok()).map(|m| std::os::unix::fs::MetadataExt::rdev(&m));
        let global = match (layouts.is_empty(), device) {
            (true, _) => {
                info!("the host reads no GPU buffers; clients share memory");
                None
            }
            (false, None) => {
                warn!("no render node; clients share memory");
                None
            }
            (false, Some(device)) => {
                let formats = [Fourcc::Xrgb8888, Fourcc::Argb8888]
                    .into_iter()
                    .flat_map(|code| layouts.iter().map(move |&m| Format { code, modifier: Modifier::from(m) }));
                match DmabufFeedbackBuilder::new(device, formats).build() {
                    Ok(feedback) => {
                        info!(node = ?node, layouts = layouts.len(), "offering GPU buffers (linux-dmabuf)");
                        Some(state.create_global_with_default_feedback::<crate::bridge::Bridge>(dh, &feedback))
                    }
                    Err(e) => {
                        warn!(error = %e, "linux-dmabuf feedback; clients share memory");
                        None
                    }
                }
            }
        };
        Gpu { state, _global: global, layouts }
    }

    /// The dmabuf as an AP GPU buffer, if the host reads it: XRGB or ARGB
    /// (as BGRX) in a layout it offered, one to four planes, not upside down.
    pub fn describe(&self, dmabuf: &Dmabuf) -> Option<GpuBuffer> {
        let format = dmabuf.format();
        let layout = u64::from(format.modifier);
        let ok = matches!(format.code, Fourcc::Xrgb8888 | Fourcc::Argb8888)
            && self.layouts.contains(&layout)
            && (1..=MAX_GPU_PLANES).contains(&dmabuf.num_planes())
            && !dmabuf.y_inverted();
        let size = dmabuf.size();
        let side = 1..=pw_proto::MAX_DIMENSION as i32;
        (ok && side.contains(&size.w) && side.contains(&size.h)).then(|| GpuBuffer {
            width: size.w as u32,
            height: size.h as u32,
            format: PixelFormat::Bgrx8888,
            layout,
            planes: dmabuf.offsets().zip(dmabuf.strides()).map(|(offset, stride)| GpuPlane { offset, stride }).collect(),
        })
    }
}
