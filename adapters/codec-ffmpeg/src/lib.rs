//! The video codec port ([`pw_frame::VideoCodec`]) on the system's FFmpeg.
//!
//! - Encoding: VA-API H.264 (`h264_vaapi`), constant QP with a per-frame
//!   offset applied as a whole-frame region of interest (Mesa's VCN honours
//!   it per frame in CQP mode; drivers that don't stay at the configured QP).
//!   BGRX is converted to NV12 on the CPU (swscale, 4 threads) and uploaded.
//! - Decoding: VA-API through libavcodec's hwaccel when the device takes it,
//!   else libavcodec's software decoder; the picture comes back to memory and
//!   is converted to BGRX. (The project ships no H.264 codec of its own: both
//!   are the system's FFmpeg and driver; docs/design/licensing-fonts-and-codecs.md.)
//!
//! Both sides run with zero frame delay: no B-frames, no lookahead, no frame
//! threading; a codec that holds a picture back is an error, not a frame of
//! latency. H.264 4:2:0 needs even sizes: odd ones are padded by a pixel and
//! cropped back.
//!
//! FFmpeg is a C library, so this crate is the one place `unsafe` is allowed:
//! every pointer is owned by one encoder or decoder and freed in its `Drop`.

#![allow(unsafe_code)]

use std::{
    ffi::{CStr, CString, c_char, c_int},
    ptr, slice,
};

use ffmpeg_sys_next as ff;
use pw_frame::{Decoded, VideoCodec, VideoDecoder, VideoEncoder, VideoError};

/// Threads for colour conversion on the CPU.
const CONVERT_THREADS: c_int = 4;

fn av_error(code: c_int) -> String {
    let mut buf = [0 as c_char; 128];
    // SAFETY: av_strerror writes a NUL-terminated string into the buffer.
    unsafe {
        ff::av_strerror(code, buf.as_mut_ptr(), buf.len());
        CStr::from_ptr(buf.as_ptr()).to_string_lossy().into_owned()
    }
}

fn check(ret: c_int, what: &str) -> Result<c_int, VideoError> {
    if ret < 0 { Err(VideoError(format!("{what}: {}", av_error(ret)))) } else { Ok(ret) }
}

fn ensure(ok: bool, what: &str) -> Result<(), VideoError> {
    if ok { Ok(()) } else { Err(VideoError(what.to_string())) }
}

fn even(n: u32) -> c_int {
    (n + (n & 1)) as c_int
}

/// Frees an AVFrame when dropped.
struct FrameGuard(*mut ff::AVFrame);

impl Drop for FrameGuard {
    fn drop(&mut self) {
        // SAFETY: the frame was allocated by av_frame_alloc (or is null).
        unsafe { ff::av_frame_free(&mut self.0) };
    }
}

/// H.264 through FFmpeg: VA-API to encode, VA-API or software to decode.
#[derive(Clone, Debug)]
pub struct FfmpegH264 {
    /// The constant QP lossy frames start from (0-51; lower is finer).
    pub qp: u32,
    /// DRM render node; None picks the default.
    pub device: Option<String>,
}

impl Default for FfmpegH264 {
    fn default() -> Self {
        Self { qp: 22, device: None }
    }
}

impl VideoCodec for FfmpegH264 {
    type Encoder = H264Encoder;
    type Decoder = H264Decoder;

    fn encoder(&self, width: u32, height: u32) -> Result<H264Encoder, VideoError> {
        H264Encoder::new(width, height, self.qp, self.device.as_deref())
    }

    fn decoder(&self, width: u32, height: u32) -> Result<H264Decoder, VideoError> {
        H264Decoder::new(width, height, self.device.as_deref())
    }
}

/// One window's VA-API H.264 encoder, at one size.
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
    /// An odd-sized picture padded to even (last column and row repeated):
    /// the converter would scale instead of pad.
    padded: Vec<u8>,
}

// SAFETY: the FFmpeg contexts are owned by this value and used from one thread at a time.
unsafe impl Send for H264Encoder {}

impl H264Encoder {
    fn new(width: u32, height: u32, qp: u32, device: Option<&str>) -> Result<Self, VideoError> {
        ensure(width > 0 && height > 0, "an empty picture")?;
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
            padded: Vec::new(),
        };
        let device = device.map(CString::new).transpose().map_err(|e| VideoError(e.to_string()))?;
        // SAFETY: each pointer is checked after allocation; Drop frees whatever
        // was made if this returns early.
        unsafe {
            check(
                ff::av_hwdevice_ctx_create(
                    &mut enc.device,
                    ff::AVHWDeviceType::AV_HWDEVICE_TYPE_VAAPI,
                    device.as_ref().map_or(ptr::null(), |d| d.as_ptr()),
                    ptr::null_mut(),
                    0,
                ),
                "open the VA-API device",
            )?;
            enc.frames = ff::av_hwframe_ctx_alloc(enc.device);
            ensure(!enc.frames.is_null(), "av_hwframe_ctx_alloc failed")?;
            let fc = (*enc.frames).data as *mut ff::AVHWFramesContext;
            (*fc).format = ff::AVPixelFormat::AV_PIX_FMT_VAAPI;
            (*fc).sw_format = ff::AVPixelFormat::AV_PIX_FMT_NV12;
            (*fc).width = ew;
            (*fc).height = eh;
            (*fc).initial_pool_size = 4;
            check(ff::av_hwframe_ctx_init(enc.frames), "init the VA-API frame pool")?;

            let codec = ff::avcodec_find_encoder_by_name(c"h264_vaapi".as_ptr());
            ensure(!codec.is_null(), "FFmpeg has no h264_vaapi encoder")?;
            enc.ctx = ff::avcodec_alloc_context3(codec);
            ensure(!enc.ctx.is_null(), "avcodec_alloc_context3 failed")?;
            let c = &mut *enc.ctx;
            c.width = ew;
            c.height = eh;
            c.time_base = ff::AVRational { num: 1, den: 60 };
            c.framerate = ff::AVRational { num: 60, den: 1 };
            c.pix_fmt = ff::AVPixelFormat::AV_PIX_FMT_VAAPI;
            c.hw_frames_ctx = ff::av_buffer_ref(enc.frames);
            c.max_b_frames = 0;
            // What swscale converts to (BT.601's matrix, limited range) from
            // sRGB, said in the stream's VUI: decoders that would guess
            // otherwise (browsers assume BT.709) then get the colours right.
            c.colorspace = ff::AVColorSpace::AVCOL_SPC_SMPTE170M;
            c.color_range = ff::AVColorRange::AVCOL_RANGE_MPEG;
            c.color_primaries = ff::AVColorPrimaries::AVCOL_PRI_BT709;
            c.color_trc = ff::AVColorTransferCharacteristic::AVCOL_TRC_IEC61966_2_1;
            // IDR pictures only when asked for.
            c.gop_size = 1 << 20;
            c.profile = ff::AV_PROFILE_H264_HIGH as c_int;
            let mut dict: *mut ff::AVDictionary = ptr::null_mut();
            let qp = CString::new(qp.to_string()).expect("digits");
            for (k, v) in [(c"rc_mode", c"CQP"), (c"qp", qp.as_c_str()), (c"async_depth", c"1")] {
                ff::av_dict_set(&mut dict, k.as_ptr(), v.as_ptr(), 0);
            }
            let ret = ff::avcodec_open2(enc.ctx, codec, &mut dict);
            ff::av_dict_free(&mut dict);
            check(ret, "open h264_vaapi")?;
            enc.pkt = ff::av_packet_alloc();
            ensure(!enc.pkt.is_null(), "av_packet_alloc failed")?;
            enc.sw = ff::av_frame_alloc();
            ensure(!enc.sw.is_null(), "av_frame_alloc failed")?;
            (*enc.sw).width = ew;
            (*enc.sw).height = eh;
            (*enc.sw).format = ff::AVPixelFormat::AV_PIX_FMT_NV12 as c_int;
            check(ff::av_frame_get_buffer(enc.sw, 0), "allocate an NV12 frame")?;
            // Same size in and out: colour conversion only, slice-threaded.
            enc.sws = ff::sws_alloc_context();
            ensure(!enc.sws.is_null(), "sws_alloc_context failed")?;
            (*enc.sws).flags = ff::SwsFlags::SWS_BILINEAR as _;
            (*enc.sws).threads = CONVERT_THREADS;
        }
        Ok(enc)
    }

    /// Raises the QP of `frame` by `offset` with a whole-frame region of interest.
    unsafe fn qp_offset(&self, frame: *mut ff::AVFrame, offset: i32) -> Result<(), VideoError> {
        if offset == 0 {
            return Ok(());
        }
        let size = std::mem::size_of::<ff::AVRegionOfInterest>();
        // SAFETY: the side data is allocated with the struct's size, then filled.
        unsafe {
            let sd = ff::av_frame_new_side_data(frame, ff::AVFrameSideDataType::AV_FRAME_DATA_REGIONS_OF_INTEREST, size);
            ensure(!sd.is_null(), "ROI side data")?;
            let roi = (*sd).data as *mut ff::AVRegionOfInterest;
            *roi = ff::AVRegionOfInterest {
                self_size: size as u32,
                top: 0,
                bottom: even(self.height),
                left: 0,
                right: even(self.width),
                // FFmpeg scales the offset by the QP range (51 for 8-bit H.264).
                qoffset: ff::AVRational { num: offset, den: 51 },
            };
        }
        Ok(())
    }
}

impl VideoEncoder for H264Encoder {
    fn encode(&mut self, picture: &[u8], key: bool, qp_offset: i32, out: &mut Vec<u8>) -> Result<bool, VideoError> {
        let (w, h) = (self.width as usize, self.height as usize);
        ensure(picture.len() == w * h * 4, "a picture of the wrong size")?;
        let (ew, eh) = (even(self.width) as usize, even(self.height) as usize);
        let picture = if (ew, eh) == (w, h) {
            picture
        } else {
            self.padded.clear();
            for y in 0..eh {
                let row = &picture[y.min(h - 1) * w * 4..][..w * 4];
                self.padded.extend_from_slice(row);
                if ew > w {
                    self.padded.extend_from_slice(&row[(w - 1) * 4..]);
                }
            }
            &self.padded
        };
        out.clear();
        let mut is_key = false;
        // SAFETY: the source frame only borrows `picture` for swscale, which
        // reads it; the other frames and the packet are this encoder's.
        unsafe {
            check(ff::av_frame_make_writable(self.sw), "make the NV12 frame writable")?;
            let src = FrameGuard(ff::av_frame_alloc());
            ensure(!src.0.is_null(), "av_frame_alloc failed")?;
            (*src.0).format = ff::AVPixelFormat::AV_PIX_FMT_BGR0 as c_int;
            (*src.0).width = ew as c_int;
            (*src.0).height = eh as c_int;
            (*src.0).data[0] = picture.as_ptr() as *mut u8;
            (*src.0).linesize[0] = (ew * 4) as c_int;
            check(ff::sws_scale_frame(self.sws, self.sw, src.0), "convert BGRX to NV12")?;
            let hw = FrameGuard(ff::av_frame_alloc());
            ensure(!hw.0.is_null(), "av_frame_alloc failed")?;
            check(ff::av_hwframe_get_buffer(self.frames, hw.0, 0), "get a VA-API surface")?;
            check(ff::av_hwframe_transfer_data(hw.0, self.sw, 0), "upload to the VA-API surface")?;
            (*hw.0).pts = self.pts;
            self.pts += 1;
            if key {
                (*hw.0).pict_type = ff::AVPictureType::AV_PICTURE_TYPE_I;
            }
            self.qp_offset(hw.0, qp_offset)?;
            check(ff::avcodec_send_frame(self.ctx, hw.0), "send the frame to the encoder")?;
            loop {
                let ret = ff::avcodec_receive_packet(self.ctx, self.pkt);
                if ret == ff::AVERROR(ff::EAGAIN) || ret == ff::AVERROR_EOF {
                    break;
                }
                check(ret, "receive a packet")?;
                let pkt = &*self.pkt;
                out.extend_from_slice(slice::from_raw_parts(pkt.data, pkt.size as usize));
                is_key |= pkt.flags & ff::AV_PKT_FLAG_KEY as c_int != 0;
                ff::av_packet_unref(self.pkt);
            }
        }
        ensure(!out.is_empty(), "the encoder held the picture back (a frame of latency)")?;
        Ok(is_key)
    }
}

impl Drop for H264Encoder {
    fn drop(&mut self) {
        // SAFETY: each pointer is null or owned by this encoder.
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

/// Picks VA-API surfaces when libavcodec offers them, else its default.
unsafe extern "C" fn vaapi_format(ctx: *mut ff::AVCodecContext, formats: *const ff::AVPixelFormat) -> ff::AVPixelFormat {
    // SAFETY: libavcodec passes a list terminated by AV_PIX_FMT_NONE.
    unsafe {
        let mut f = formats;
        while *f != ff::AVPixelFormat::AV_PIX_FMT_NONE {
            if *f == ff::AVPixelFormat::AV_PIX_FMT_VAAPI {
                return *f;
            }
            f = f.add(1);
        }
        ff::avcodec_default_get_format(ctx, formats)
    }
}

/// One window's H.264 decoder, at one size.
pub struct H264Decoder {
    width: u32,
    height: u32,
    device: *mut ff::AVBufferRef,
    ctx: *mut ff::AVCodecContext,
    frame: *mut ff::AVFrame,
    sw: *mut ff::AVFrame,
    pkt: *mut ff::AVPacket,
    sws: *mut ff::SwsContext,
}

// SAFETY: as for the encoder.
unsafe impl Send for H264Decoder {}

impl H264Decoder {
    fn new(width: u32, height: u32, device: Option<&str>) -> Result<Self, VideoError> {
        let mut dec = Self {
            width,
            height,
            device: ptr::null_mut(),
            ctx: ptr::null_mut(),
            frame: ptr::null_mut(),
            sw: ptr::null_mut(),
            pkt: ptr::null_mut(),
            sws: ptr::null_mut(),
        };
        let device = device.map(CString::new).transpose().map_err(|e| VideoError(e.to_string()))?;
        // SAFETY: as for the encoder.
        unsafe {
            let codec = ff::avcodec_find_decoder(ff::AVCodecID::AV_CODEC_ID_H264);
            ensure(!codec.is_null(), "FFmpeg has no H.264 decoder")?;
            dec.ctx = ff::avcodec_alloc_context3(codec);
            ensure(!dec.ctx.is_null(), "avcodec_alloc_context3 failed")?;
            (*dec.ctx).flags |= ff::AV_CODEC_FLAG_LOW_DELAY as c_int;
            (*dec.ctx).thread_count = 1;
            let hw = ff::av_hwdevice_ctx_create(
                &mut dec.device,
                ff::AVHWDeviceType::AV_HWDEVICE_TYPE_VAAPI,
                device.as_ref().map_or(ptr::null(), |d| d.as_ptr()),
                ptr::null_mut(),
                0,
            );
            if hw >= 0 {
                (*dec.ctx).hw_device_ctx = ff::av_buffer_ref(dec.device);
                (*dec.ctx).get_format = Some(vaapi_format);
            } else {
                tracing::info!(error = %av_error(hw), "no VA-API device: decoding H.264 in software");
            }
            check(ff::avcodec_open2(dec.ctx, codec, ptr::null_mut()), "open the H.264 decoder")?;
            dec.frame = ff::av_frame_alloc();
            dec.sw = ff::av_frame_alloc();
            dec.pkt = ff::av_packet_alloc();
            ensure(!dec.frame.is_null() && !dec.sw.is_null() && !dec.pkt.is_null(), "allocation failed")?;
        }
        Ok(dec)
    }
}

impl VideoDecoder for H264Decoder {
    fn decode(&mut self, access_unit: &[u8], out: &mut Vec<u8>) -> Result<Decoded, VideoError> {
        let (w, h) = (self.width as usize, self.height as usize);
        // SAFETY: the packet gets its own copy of the access unit; the frames
        // and the converter are this decoder's.
        unsafe {
            check(ff::av_new_packet(self.pkt, access_unit.len() as c_int), "allocate a packet")?;
            ptr::copy_nonoverlapping(access_unit.as_ptr(), (*self.pkt).data, access_unit.len());
            let sent = ff::avcodec_send_packet(self.ctx, self.pkt);
            ff::av_packet_unref(self.pkt);
            check(sent, "send the packet to the decoder")?;
            let ret = ff::avcodec_receive_frame(self.ctx, self.frame);
            if ret == ff::AVERROR(ff::EAGAIN) {
                return Err(VideoError("the decoder held the picture back (a frame of latency)".into()));
            }
            check(ret, "receive the picture")?;
            // A VA-API surface comes back to memory first (NV12).
            let src = if (*self.frame).format == ff::AVPixelFormat::AV_PIX_FMT_VAAPI as c_int {
                ff::av_frame_unref(self.sw);
                check(ff::av_hwframe_transfer_data(self.sw, self.frame, 0), "download the picture")?;
                self.sw
            } else {
                self.frame
            };
            let f = &*src;
            ensure(f.width >= w as c_int && f.height >= h as c_int, "a picture smaller than the window")?;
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
            ensure(!self.sws.is_null(), "no converter to BGRX")?;
            out.resize(w * h * 4, 0);
            let dst = [out.as_mut_ptr()];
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
        Ok(Decoded::Now)
    }
}

impl Drop for H264Decoder {
    fn drop(&mut self) {
        // SAFETY: each pointer is null or owned by this decoder.
        unsafe {
            ff::av_packet_free(&mut self.pkt);
            ff::av_frame_free(&mut self.frame);
            ff::av_frame_free(&mut self.sw);
            if !self.sws.is_null() {
                ff::sws_freeContext(self.sws);
            }
            ff::avcodec_free_context(&mut self.ctx);
            ff::av_buffer_unref(&mut self.device);
        }
    }
}
