//! H.264 for the spike, through FFmpeg: VA-API hardware encoding on the host,
//! libavcodec software decoding on the viewer. THROWAWAY.
//!
//! Both sides are configured for zero frame delay: every frame sent to the
//! encoder comes straight back out as one access unit, and every access unit
//! sent to the decoder comes straight back out as a picture. No B-frames, no
//! lookahead, no frame threading. Anything that buffers is reported as an error
//! rather than silently adding a frame of latency.
//!
//! Frames are tightly packed BGRX at any size. H.264 4:2:0 needs even
//! dimensions, so the encoder pads odd sizes by one pixel and the decoder
//! crops back to the size it is told.

use std::{
    ffi::{CStr, CString, c_char, c_int},
    ptr, slice,
    time::{Duration, Instant},
};

use anyhow::{Result, anyhow, bail, ensure};
use ffmpeg_sys_next as ff;

mod gpu;
pub use gpu::{DmabufDesc, GpuFrame, GpuPipeline};

pub(crate) fn check(ret: c_int, what: &str) -> Result<c_int> {
    if ret < 0 { Err(anyhow!("{what}: {}", av_error(ret))) } else { Ok(ret) }
}

fn av_error(code: c_int) -> String {
    let mut buf = [0 as c_char; 128];
    unsafe {
        ff::av_strerror(code, buf.as_mut_ptr(), buf.len());
        CStr::from_ptr(buf.as_ptr()).to_string_lossy().into_owned()
    }
}

pub(crate) fn even(n: u32) -> c_int {
    (n + (n & 1)) as c_int
}

/// Frees an AVFrame when dropped.
pub(crate) struct FrameGuard(pub(crate) *mut ff::AVFrame);
impl Drop for FrameGuard {
    fn drop(&mut self) {
        unsafe { ff::av_frame_free(&mut self.0) };
    }
}

/// Threads for colour conversion on the CPU.
const CONVERT_THREADS: c_int = 4;

pub struct EncoderOptions {
    /// Constant QP (0-51, lower is better quality and more bits).
    pub qp: u32,
    /// DRM render node, e.g. /dev/dri/renderD128. None picks the default.
    pub device: Option<String>,
}

impl Default for EncoderOptions {
    fn default() -> Self {
        Self { qp: 22, device: None }
    }
}

/// One window's VA-API H.264 encoder. Sized at creation: make a new one when the
/// window size changes (its first frame is a keyframe).
pub struct H264Encoder {
    width: u32,
    height: u32,
    device: *mut ff::AVBufferRef,
    frames: *mut ff::AVBufferRef,
    ctx: *mut ff::AVCodecContext,
    sw: *mut ff::AVFrame,
    sws: *mut ff::SwsContext,
    pkt: *mut ff::AVPacket,
    pts: i64,
    /// How long `new` took, for logging.
    pub setup: Duration,
    /// Where the last `encode` spent its time.
    pub last: EncodeTimings,
    /// Added to the configured QP for the next frames (rate control; positive
    /// is coarser). Applied as a whole-frame region of interest, which VA-API
    /// takes per frame in CQP mode; drivers without ROI support ignore it
    /// (FFmpeg warns once).
    pub qp_offset: i32,
}

/// Phases of one `encode` call.
#[derive(Clone, Copy, Debug, Default)]
pub struct EncodeTimings {
    /// BGRX -> NV12 on the CPU (swscale).
    pub convert: Duration,
    /// Copy into a VA-API surface.
    pub upload: Duration,
    /// Hardware encode, including waiting for the GPU.
    pub encode: Duration,
}

// The FFmpeg contexts are only ever used from one thread at a time.
unsafe impl Send for H264Encoder {}

impl H264Encoder {
    pub fn new(width: u32, height: u32, opts: &EncoderOptions) -> Result<Self> {
        Self::build(width, height, opts, None)
    }

    /// An encoder fed GPU frames (NV12 VA-API surfaces from a [`GpuPipeline`],
    /// in `frames`' pool): no CPU colour conversion or upload at all.
    pub fn new_gpu(width: u32, height: u32, opts: &EncoderOptions, frame: &GpuFrame) -> Result<Self> {
        Self::build(width, height, opts, Some(frame.frames_ctx()))
    }

    fn build(width: u32, height: u32, opts: &EncoderOptions, external: Option<*mut ff::AVBufferRef>) -> Result<Self> {
        ensure!(width > 0 && height > 0, "empty frame");
        let started = Instant::now();
        let (ew, eh) = (even(width), even(height));
        let mut enc = Self {
            width,
            height,
            device: ptr::null_mut(),
            frames: ptr::null_mut(),
            ctx: ptr::null_mut(),
            sw: ptr::null_mut(),
            sws: ptr::null_mut(),
            pkt: ptr::null_mut(),
            pts: 0,
            setup: Default::default(),
            last: Default::default(),
            qp_offset: 0,
        };
        // From here on, Drop frees whatever has been created if we bail.
        unsafe {
          if let Some(frames) = external {
            enc.frames = ff::av_buffer_ref(frames);
            let fc = (*enc.frames).data as *mut ff::AVHWFramesContext;
            enc.device = ff::av_buffer_ref((*fc).device_ref);
          } else {
            let device = opts.device.as_deref().map(CString::new).transpose()?;
            check(
                ff::av_hwdevice_ctx_create(
                    &mut enc.device,
                    ff::AVHWDeviceType::AV_HWDEVICE_TYPE_VAAPI,
                    device.as_ref().map_or(ptr::null(), |d| d.as_ptr()),
                    ptr::null_mut(),
                    0,
                ),
                "open VA-API device",
            )?;

            enc.frames = ff::av_hwframe_ctx_alloc(enc.device);
            ensure!(!enc.frames.is_null(), "av_hwframe_ctx_alloc failed");
            let fc = (*enc.frames).data as *mut ff::AVHWFramesContext;
            (*fc).format = ff::AVPixelFormat::AV_PIX_FMT_VAAPI;
            (*fc).sw_format = ff::AVPixelFormat::AV_PIX_FMT_NV12;
            (*fc).width = ew;
            (*fc).height = eh;
            (*fc).initial_pool_size = 4;
            check(ff::av_hwframe_ctx_init(enc.frames), "init VA-API frame pool")?;
          }

            let codec = ff::avcodec_find_encoder_by_name(c"h264_vaapi".as_ptr());
            ensure!(!codec.is_null(), "FFmpeg has no h264_vaapi encoder");
            enc.ctx = ff::avcodec_alloc_context3(codec);
            ensure!(!enc.ctx.is_null(), "avcodec_alloc_context3 failed");
            let c = &mut *enc.ctx;
            c.width = ew;
            c.height = eh;
            c.time_base = ff::AVRational { num: 1, den: 60 };
            c.framerate = ff::AVRational { num: 60, den: 1 };
            c.pix_fmt = ff::AVPixelFormat::AV_PIX_FMT_VAAPI;
            c.hw_frames_ctx = ff::av_buffer_ref(enc.frames);
            c.max_b_frames = 0;
            // Keyframes only when a stream starts or the size changes.
            c.gop_size = 1 << 20;
            c.profile = ff::AV_PROFILE_H264_HIGH as c_int;

            let mut dict: *mut ff::AVDictionary = ptr::null_mut();
            let qp = CString::new(opts.qp.to_string())?;
            for (k, v) in [(c"rc_mode", c"CQP"), (c"qp", qp.as_c_str()), (c"async_depth", c"1")] {
                ff::av_dict_set(&mut dict, k.as_ptr(), v.as_ptr(), 0);
            }
            let ret = ff::avcodec_open2(enc.ctx, codec, &mut dict);
            ff::av_dict_free(&mut dict);
            check(ret, "open h264_vaapi")?;
            enc.pkt = ff::av_packet_alloc();
            ensure!(!enc.pkt.is_null(), "av_packet_alloc failed");
            if external.is_some() {
                enc.setup = started.elapsed();
                return Ok(enc);
            }

            enc.sw = ff::av_frame_alloc();
            ensure!(!enc.sw.is_null(), "av_frame_alloc failed");
            (*enc.sw).width = ew;
            (*enc.sw).height = eh;
            (*enc.sw).format = ff::AVPixelFormat::AV_PIX_FMT_NV12 as c_int;
            check(ff::av_frame_get_buffer(enc.sw, 0), "allocate NV12 frame")?;

            // Same size in and out: only colour conversion and chroma
            // subsampling, slice-threaded (single-threaded it took 11-13 ms
            // per 4K frame, the biggest part of a CPU frame's encode).
            enc.sws = ff::sws_alloc_context();
            if !enc.sws.is_null() {
                (*enc.sws).flags = ff::SwsFlags::SWS_BILINEAR as _;
                (*enc.sws).threads = CONVERT_THREADS;
            }
            ensure!(!enc.sws.is_null(), "sws_alloc_context failed");
        }
        enc.setup = started.elapsed();
        Ok(enc)
    }

    pub fn size(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    /// Encodes one BGRX frame and returns (is_keyframe, Annex B access unit).
    pub fn encode(&mut self, bgrx: &[u8], force_key: bool) -> Result<(bool, Vec<u8>)> {
        let (w, h) = (self.width as usize, self.height as usize);
        ensure!(bgrx.len() == w * h * 4, "frame is {} bytes, expected {}x{} BGRX", bgrx.len(), w, h);
        let t0 = Instant::now();
        unsafe {
            check(ff::av_frame_make_writable(self.sw), "make NV12 frame writable")?;
            // A frame header around the caller's pixels (not reference counted: swscale only reads it).
            let src = FrameGuard(ff::av_frame_alloc());
            ensure!(!src.0.is_null(), "av_frame_alloc failed");
            (*src.0).format = ff::AVPixelFormat::AV_PIX_FMT_BGR0 as c_int;
            (*src.0).width = w as c_int;
            (*src.0).height = h as c_int;
            (*src.0).data[0] = bgrx.as_ptr() as *mut u8;
            (*src.0).linesize[0] = (w * 4) as c_int;
            check(ff::sws_scale_frame(self.sws, self.sw, src.0), "convert BGRX to NV12")?;

            let t1 = Instant::now();
            let hw = FrameGuard(ff::av_frame_alloc());
            ensure!(!hw.0.is_null(), "av_frame_alloc failed");
            check(ff::av_hwframe_get_buffer(self.frames, hw.0, 0), "get VA-API surface")?;
            check(ff::av_hwframe_transfer_data(hw.0, self.sw, 0), "upload to VA-API surface")?;
            let t2 = Instant::now();
            (*hw.0).pts = self.pts;
            self.pts += 1;
            if force_key {
                (*hw.0).pict_type = ff::AVPictureType::AV_PICTURE_TYPE_I;
            }
            self.apply_qp_offset(hw.0)?;
            check(ff::avcodec_send_frame(self.ctx, hw.0), "send frame to encoder")?;
            let (key, out) = self.receive()?;
            self.last = EncodeTimings { convert: t1 - t0, upload: t2 - t1, encode: t2.elapsed() };
            Ok((key, out))
        }
    }

    /// Encodes a GPU frame (from the pool this encoder was made with by [`H264Encoder::new_gpu`]).
    pub fn encode_gpu(&mut self, frame: &GpuFrame, force_key: bool) -> Result<(bool, Vec<u8>)> {
        let t0 = Instant::now();
        unsafe {
            let hw = FrameGuard(ff::av_frame_clone(frame.as_ptr()));
            ensure!(!hw.0.is_null(), "av_frame_clone failed");
            (*hw.0).pts = self.pts;
            self.pts += 1;
            (*hw.0).pict_type =
                if force_key { ff::AVPictureType::AV_PICTURE_TYPE_I } else { ff::AVPictureType::AV_PICTURE_TYPE_NONE };
            self.apply_qp_offset(hw.0)?;
            check(ff::avcodec_send_frame(self.ctx, hw.0), "send GPU frame to encoder")?;
            let (key, out) = self.receive()?;
            self.last = EncodeTimings { convert: Duration::ZERO, upload: Duration::ZERO, encode: t0.elapsed() };
            Ok((key, out))
        }
    }

    unsafe fn apply_qp_offset(&self, frame: *mut ff::AVFrame) -> Result<()> {
        if self.qp_offset == 0 {
            return Ok(());
        }
        unsafe {
            let size = std::mem::size_of::<ff::AVRegionOfInterest>();
            let sd = ff::av_frame_new_side_data(frame, ff::AVFrameSideDataType::AV_FRAME_DATA_REGIONS_OF_INTEREST, size);
            ensure!(!sd.is_null(), "ROI side data");
            let roi = (*sd).data as *mut ff::AVRegionOfInterest;
            *roi = ff::AVRegionOfInterest {
                self_size: size as u32,
                top: 0,
                bottom: even(self.height),
                left: 0,
                right: even(self.width),
                // FFmpeg scales qoffset by the QP range (51 for 8-bit H.264).
                qoffset: ff::AVRational { num: self.qp_offset, den: 51 },
            };
        }
        Ok(())
    }

    unsafe fn receive(&mut self) -> Result<(bool, Vec<u8>)> {
        let mut out = Vec::new();
        let mut key = false;
        loop {
            let ret = unsafe { ff::avcodec_receive_packet(self.ctx, self.pkt) };
            if ret == ff::AVERROR(libc::EAGAIN) || ret == ff::AVERROR_EOF {
                break;
            }
            check(ret, "receive packet")?;
            let pkt = unsafe { &*self.pkt };
            out.extend_from_slice(unsafe { slice::from_raw_parts(pkt.data, pkt.size as usize) });
            key |= pkt.flags & ff::AV_PKT_FLAG_KEY as c_int != 0;
            unsafe { ff::av_packet_unref(self.pkt) };
        }
        ensure!(!out.is_empty(), "encoder held the frame back (would add a frame of latency)");
        Ok((key, out))
    }
}

impl Drop for H264Encoder {
    fn drop(&mut self) {
        unsafe {
            ff::av_packet_free(&mut self.pkt);
            if !self.sws.is_null() {
                ff::sws_freeContext(self.sws);
            }
            ff::av_frame_free(&mut self.sw);
            ff::avcodec_free_context(&mut self.ctx);
            ff::av_buffer_unref(&mut self.frames);
            ff::av_buffer_unref(&mut self.device);
        }
    }
}

/// libavcodec's software H.264 decoder, single-threaded for zero frame delay.
pub struct H264Decoder {
    ctx: *mut ff::AVCodecContext,
    frame: *mut ff::AVFrame,
    pkt: *mut ff::AVPacket,
    sws: *mut ff::SwsContext,
    out: Vec<u8>,
}

unsafe impl Send for H264Decoder {}

impl H264Decoder {
    pub fn new() -> Result<Self> {
        let mut dec =
            Self { ctx: ptr::null_mut(), frame: ptr::null_mut(), pkt: ptr::null_mut(), sws: ptr::null_mut(), out: Vec::new() };
        unsafe {
            let codec = ff::avcodec_find_decoder(ff::AVCodecID::AV_CODEC_ID_H264);
            ensure!(!codec.is_null(), "FFmpeg has no H.264 decoder");
            dec.ctx = ff::avcodec_alloc_context3(codec);
            ensure!(!dec.ctx.is_null(), "avcodec_alloc_context3 failed");
            (*dec.ctx).flags |= ff::AV_CODEC_FLAG_LOW_DELAY as c_int;
            (*dec.ctx).thread_count = 1;
            check(ff::avcodec_open2(dec.ctx, codec, ptr::null_mut()), "open H.264 decoder")?;
            dec.frame = ff::av_frame_alloc();
            dec.pkt = ff::av_packet_alloc();
            ensure!(!dec.frame.is_null() && !dec.pkt.is_null(), "allocation failed");
        }
        Ok(dec)
    }

    /// Decodes one access unit and returns the picture as tightly packed BGRX,
    /// cropped to `width` x `height`.
    pub fn decode(&mut self, access_unit: &[u8], width: u32, height: u32) -> Result<&[u8]> {
        let (w, h) = (width as usize, height as usize);
        unsafe {
            check(ff::av_new_packet(self.pkt, access_unit.len() as c_int), "allocate packet")?;
            ptr::copy_nonoverlapping(access_unit.as_ptr(), (*self.pkt).data, access_unit.len());
            let sent = ff::avcodec_send_packet(self.ctx, self.pkt);
            ff::av_packet_unref(self.pkt);
            check(sent, "send packet to decoder")?;

            let ret = ff::avcodec_receive_frame(self.ctx, self.frame);
            if ret == ff::AVERROR(libc::EAGAIN) {
                bail!("decoder held the picture back (would add a frame of latency)");
            }
            check(ret, "receive picture")?;
            let f = &*self.frame;
            ensure!(f.width >= w as c_int && f.height >= h as c_int, "picture {}x{} smaller than {w}x{h}", f.width, f.height);
            let format: ff::AVPixelFormat = std::mem::transmute(f.format);
            self.sws = ff::sws_getCachedContext(
                self.sws,
                w as c_int,
                h as c_int,
                format,
                w as c_int,
                h as c_int,
                ff::AVPixelFormat::AV_PIX_FMT_BGR0,
                ff::SwsFlags::SWS_BILINEAR as c_int,
                ptr::null_mut(),
                ptr::null_mut(),
                ptr::null(),
            );
            ensure!(!self.sws.is_null(), "sws_getCachedContext -> BGR0 failed");
            self.out.resize(w * h * 4, 0);
            let dst = [self.out.as_mut_ptr()];
            let dst_stride = [(w * 4) as c_int];
            ff::sws_scale(
                self.sws,
                f.data.as_ptr() as *const *const u8,
                f.linesize.as_ptr(),
                0,
                h as c_int,
                dst.as_ptr(),
                dst_stride.as_ptr(),
            );
            ff::av_frame_unref(self.frame);
        }
        Ok(&self.out)
    }
}

impl Drop for H264Decoder {
    fn drop(&mut self) {
        unsafe {
            ff::av_packet_free(&mut self.pkt);
            ff::av_frame_free(&mut self.frame);
            if !self.sws.is_null() {
                ff::sws_freeContext(self.sws);
            }
            ff::avcodec_free_context(&mut self.ctx);
        }
    }
}

/// PSNR in dB over the B, G and R channels of two equally sized BGRX frames.
pub fn psnr_bgrx(a: &[u8], b: &[u8]) -> f64 {
    assert_eq!(a.len(), b.len());
    let (mut sum, mut n) = (0u64, 0u64);
    for (pa, pb) in a.chunks_exact(4).zip(b.chunks_exact(4)) {
        for c in 0..3 {
            let d = pa[c] as i64 - pb[c] as i64;
            sum += (d * d) as u64;
        }
        n += 3;
    }
    if sum == 0 { f64::INFINITY } else { 10.0 * (255.0f64 * 255.0 / (sum as f64 / n as f64)).log10() }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Needs a VA-API device; skipped (passes) without one.
    #[test]
    fn round_trip_odd_size_with_zero_delay() {
        let (w, h) = (321u32, 203u32);
        let mut enc = match H264Encoder::new(w, h, &EncoderOptions::default()) {
            Ok(e) => e,
            Err(e) => return eprintln!("skipping, no VA-API: {e:#}"),
        };
        let mut dec = H264Decoder::new().unwrap();
        let mut frame = vec![0u8; (w * h * 4) as usize];
        for i in 0..5u32 {
            for (p, px) in frame.chunks_exact_mut(4).enumerate() {
                let (x, y) = (p as u32 % w, p as u32 / w);
                px.copy_from_slice(&[((x + i * 7) % 256) as u8, (y % 256) as u8, 128, 0]);
            }
            let (key, au) = enc.encode(&frame, false).unwrap();
            assert_eq!(key, i == 0, "only the first frame is a keyframe");
            let out = dec.decode(&au, w, h).unwrap();
            let psnr = psnr_bgrx(&frame, out);
            assert!(psnr > 30.0, "frame {i}: psnr {psnr:.1}");
        }
    }
}
