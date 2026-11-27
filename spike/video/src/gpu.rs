//! GPU frames from apps' dmabufs, through VA-API: map the dmabuf as a VA
//! surface (no copy), then either convert it to NV12 on the GPU for the
//! hardware encoder, or download it to system memory for CPU codecs. Spike
//! phase B of the dmabuf work (see the plan's Stage 0 investigation list).

use std::{
    ffi::{CString, c_int},
    os::fd::RawFd,
    ptr,
    time::{Duration, Instant},
};

use anyhow::{Result, ensure};
use ffmpeg_sys_next as ff;

use crate::{FrameGuard, check, even};

/// One single-plane RGB dmabuf, as a Wayland client shared it. The fd stays
/// owned by the caller and must stay open until the call returns.
#[derive(Clone, Copy, Debug)]
pub struct DmabufDesc {
    pub fd: RawFd,
    pub width: u32,
    pub height: u32,
    /// DRM fourcc (e.g. XR24 for XRGB8888).
    pub fourcc: u32,
    pub modifier: u64,
    pub offset: u32,
    pub pitch: u32,
}

/// An NV12 VA-API surface, ready for [`crate::H264Encoder::encode_gpu`].
pub struct GpuFrame(*mut ff::AVFrame);

// SAFETY: the frame owns references to VA-API surfaces, which libva lets any
// thread use; it's only ever used by one thread at a time.
unsafe impl Send for GpuFrame {}
unsafe impl Sync for GpuFrame {}

impl GpuFrame {
    pub fn as_ptr(&self) -> *const ff::AVFrame {
        self.0
    }

    pub(crate) fn frames_ctx(&self) -> *mut ff::AVBufferRef {
        unsafe { (*self.0).hw_frames_ctx }
    }

    pub fn size(&self) -> (u32, u32) {
        unsafe { ((*self.0).width as u32, (*self.0).height as u32) }
    }
}

impl Drop for GpuFrame {
    fn drop(&mut self) {
        unsafe { ff::av_frame_free(&mut self.0) };
    }
}

/// Per input size: a frames context for mapping RGB dmabufs, and a filter
/// graph that converts them to (even-sized) NV12.
struct Sized {
    width: u32,
    height: u32,
    rgb_frames: *mut ff::AVBufferRef,
    graph: *mut ff::AVFilterGraph,
    src: *mut ff::AVFilterContext,
    sink: *mut ff::AVFilterContext,
}

impl Drop for Sized {
    fn drop(&mut self) {
        unsafe {
            ff::avfilter_graph_free(&mut self.graph);
            ff::av_buffer_unref(&mut self.rgb_frames);
        }
    }
}

pub struct GpuPipeline {
    device: *mut ff::AVBufferRef,
    sized: Option<Sized>,
    /// Time spent in the last import (map + convert or download).
    pub last: Duration,
}

// SAFETY: as for GpuFrame; the pipeline is used by the compositor thread only.
unsafe impl Send for GpuPipeline {}

impl GpuPipeline {
    pub fn new() -> Result<Self> {
        let mut device = ptr::null_mut();
        unsafe {
            check(
                ff::av_hwdevice_ctx_create(&mut device, ff::AVHWDeviceType::AV_HWDEVICE_TYPE_VAAPI, ptr::null(), ptr::null_mut(), 0),
                "open VA-API device",
            )?;
        }
        Ok(Self { device, sized: None, last: Duration::ZERO })
    }

    /// Converts the dmabuf to an NV12 GPU frame (its size rounded up to even).
    /// The GPU reads the dmabuf asynchronously: keep the client's buffer until
    /// the frame has been used (or at least until its next commit).
    pub fn convert(&mut self, desc: &DmabufDesc) -> Result<GpuFrame> {
        let started = Instant::now();
        let sized = self.sized_for(desc.width, desc.height)?;
        unsafe {
            let mapped = map_dmabuf(sized.rgb_frames, desc)?;
            check(
                ff::av_buffersrc_add_frame_flags(sized.src, mapped.0, ff::AV_BUFFERSRC_FLAG_KEEP_REF as c_int),
                "feed the VA-API scaler",
            )?;
            let out = ff::av_frame_alloc();
            ensure!(!out.is_null(), "av_frame_alloc failed");
            let frame = GpuFrame(out);
            check(ff::av_buffersink_get_frame(sized.sink, out), "convert to NV12 on the GPU")?;
            self.last = started.elapsed();
            Ok(frame)
        }
    }

    /// Downloads the dmabuf to tightly packed BGRX in system memory, through
    /// VA-API (the driver copies with the GPU, instead of the CPU reading
    /// uncached memory).
    pub fn download(&mut self, desc: &DmabufDesc) -> Result<Vec<u8>> {
        let started = Instant::now();
        let sized = self.sized_for(desc.width, desc.height)?;
        unsafe {
            let mapped = map_dmabuf(sized.rgb_frames, desc)?;
            let sw = FrameGuard(ff::av_frame_alloc());
            ensure!(!sw.0.is_null(), "av_frame_alloc failed");
            (*sw.0).format = ff::AVPixelFormat::AV_PIX_FMT_BGR0 as c_int;
            check(ff::av_hwframe_transfer_data(sw.0, mapped.0, 0), "download from VA-API")?;
            let (w, h) = (desc.width as usize, desc.height as usize);
            let stride = (*sw.0).linesize[0] as usize;
            let data = (*sw.0).data[0];
            let mut out = Vec::with_capacity(w * h * 4);
            for row in 0..h {
                out.extend_from_slice(std::slice::from_raw_parts(data.add(row * stride), w * 4));
            }
            self.last = started.elapsed();
            Ok(out)
        }
    }

    fn sized_for(&mut self, width: u32, height: u32) -> Result<&mut Sized> {
        if self.sized.as_ref().is_none_or(|s| (s.width, s.height) != (width, height)) {
            self.sized = None;
            self.sized = Some(unsafe { self.build(width, height)? });
        }
        Ok(self.sized.as_mut().expect("just built"))
    }

    unsafe fn build(&self, width: u32, height: u32) -> Result<Sized> {
        unsafe {
            let rgb_frames = ff::av_hwframe_ctx_alloc(self.device);
            ensure!(!rgb_frames.is_null(), "av_hwframe_ctx_alloc failed");
            let mut sized = Sized { width, height, rgb_frames, graph: ptr::null_mut(), src: ptr::null_mut(), sink: ptr::null_mut() };
            let fc = (*rgb_frames).data as *mut ff::AVHWFramesContext;
            (*fc).format = ff::AVPixelFormat::AV_PIX_FMT_VAAPI;
            (*fc).sw_format = ff::AVPixelFormat::AV_PIX_FMT_BGR0;
            (*fc).width = width as c_int;
            (*fc).height = height as c_int;
            // Surfaces come from mapping dmabufs, not from a pool.
            (*fc).initial_pool_size = 0;
            check(ff::av_hwframe_ctx_init(rgb_frames), "init VA-API RGB frames")?;

            sized.graph = ff::avfilter_graph_alloc();
            ensure!(!sized.graph.is_null(), "avfilter_graph_alloc failed");
            // A hardware pixel format needs its frames context before the
            // source initialises, so allocate, set parameters, then init.
            sized.src = ff::avfilter_graph_alloc_filter(sized.graph, ff::avfilter_get_by_name(c"buffer".as_ptr()), c"in".as_ptr());
            ensure!(!sized.src.is_null(), "allocate buffer source");
            let par = ff::av_buffersrc_parameters_alloc();
            ensure!(!par.is_null(), "av_buffersrc_parameters_alloc failed");
            (*par).format = ff::AVPixelFormat::AV_PIX_FMT_VAAPI as c_int;
            (*par).width = width as c_int;
            (*par).height = height as c_int;
            (*par).time_base = ff::AVRational { num: 1, den: 60 };
            (*par).sample_aspect_ratio = ff::AVRational { num: 1, den: 1 };
            (*par).hw_frames_ctx = ff::av_buffer_ref(rgb_frames);
            let ret = ff::av_buffersrc_parameters_set(sized.src, par);
            ff::av_buffer_unref(&mut (*par).hw_frames_ctx);
            ff::av_free(par as *mut _);
            check(ret, "set buffer source frames")?;
            check(ff::avfilter_init_str(sized.src, ptr::null()), "init buffer source")?;
            let scale_args = CString::new(format!("format=nv12:w={}:h={}", even(width), even(height)))?;
            let mut scale = ptr::null_mut();
            check(
                ff::avfilter_graph_create_filter(
                    &mut scale,
                    ff::avfilter_get_by_name(c"scale_vaapi".as_ptr()),
                    c"scale".as_ptr(),
                    scale_args.as_ptr(),
                    ptr::null_mut(),
                    sized.graph,
                ),
                "create scale_vaapi (GPU colour conversion)",
            )?;
            check(
                ff::avfilter_graph_create_filter(
                    &mut sized.sink,
                    ff::avfilter_get_by_name(c"buffersink".as_ptr()),
                    c"out".as_ptr(),
                    ptr::null(),
                    ptr::null_mut(),
                    sized.graph,
                ),
                "create buffer sink",
            )?;
            check(ff::avfilter_link(sized.src, 0, scale, 0), "link source to scaler")?;
            check(ff::avfilter_link(scale, 0, sized.sink, 0), "link scaler to sink")?;
            check(ff::avfilter_graph_config(sized.graph, ptr::null_mut()), "configure the GPU filter graph")?;
            Ok(sized)
        }
    }
}

impl Drop for GpuPipeline {
    fn drop(&mut self) {
        self.sized = None;
        unsafe { ff::av_buffer_unref(&mut self.device) };
    }
}

/// Maps a dmabuf as a VA-API surface in `rgb_frames` (no copy).
unsafe fn map_dmabuf(rgb_frames: *mut ff::AVBufferRef, desc: &DmabufDesc) -> Result<FrameGuard> {
    unsafe {
        // The DRM descriptor lives in an AVBuffer, so the mapping can hold a reference to it.
        let drm = ff::av_mallocz(std::mem::size_of::<ff::AVDRMFrameDescriptor>()) as *mut ff::AVDRMFrameDescriptor;
        ensure!(!drm.is_null(), "av_mallocz failed");
        let d = &mut *drm;
        d.nb_objects = 1;
        d.objects[0].fd = desc.fd;
        d.objects[0].size = (desc.offset + desc.pitch * desc.height) as usize;
        d.objects[0].format_modifier = desc.modifier;
        d.nb_layers = 1;
        d.layers[0].format = desc.fourcc;
        d.layers[0].nb_planes = 1;
        d.layers[0].planes[0].object_index = 0;
        d.layers[0].planes[0].offset = desc.offset as isize;
        d.layers[0].planes[0].pitch = desc.pitch as isize;
        let buf = ff::av_buffer_create(drm as *mut u8, std::mem::size_of::<ff::AVDRMFrameDescriptor>(), Some(ff::av_buffer_default_free), ptr::null_mut(), 0);
        ensure!(!buf.is_null(), "av_buffer_create failed");

        let src = FrameGuard(ff::av_frame_alloc());
        ensure!(!src.0.is_null(), "av_frame_alloc failed");
        (*src.0).format = ff::AVPixelFormat::AV_PIX_FMT_DRM_PRIME as c_int;
        (*src.0).width = desc.width as c_int;
        (*src.0).height = desc.height as c_int;
        (*src.0).buf[0] = buf;
        (*src.0).data[0] = drm as *mut u8;

        let dst = FrameGuard(ff::av_frame_alloc());
        ensure!(!dst.0.is_null(), "av_frame_alloc failed");
        (*dst.0).format = ff::AVPixelFormat::AV_PIX_FMT_VAAPI as c_int;
        (*dst.0).hw_frames_ctx = ff::av_buffer_ref(rgb_frames);
        check(ff::av_hwframe_map(dst.0, src.0, ff::AV_HWFRAME_MAP_READ as c_int), "map dmabuf as a VA-API surface")?;
        Ok(dst)
    }
}
