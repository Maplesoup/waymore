//! Microsoft's H.264 decoder MFT, driven synchronously: each access unit
//! in, its picture out (low-latency mode holds none back), NV12 in memory
//! converted to BGRX.
//!
//! COM and Media Foundation are C ABIs, so this file is where the crate's
//! `unsafe` lives (allowed 2026-12-17). Each call's safety rests on the
//! same few facts, said once here: the interfaces are owned (`windows`'s
//! smart pointers release them), every pointer passed is to a local or a
//! field that outlives the call, a locked buffer is read only between its
//! `Lock` and `Unlock` and only within the length `Lock` gave.
#![allow(unsafe_code)]

use std::mem::ManuallyDrop;
use std::sync::OnceLock;

use pw_frame::VideoError;
use windows::Win32::Media::MediaFoundation::{
    CLSID_MSH264DecoderMFT, IMFMediaType, IMFSample, IMFTransform, MF_E_TRANSFORM_NEED_MORE_INPUT, MF_E_TRANSFORM_STREAM_CHANGE,
    MF_LOW_LATENCY, MF_MT_DEFAULT_STRIDE, MF_MT_FRAME_SIZE, MF_MT_INTERLACE_MODE, MF_MT_MAJOR_TYPE, MF_MT_SUBTYPE, MF_VERSION,
    MFCreateMediaType, MFCreateMemoryBuffer, MFCreateSample, MFMediaType_Video, MFSTARTUP_LITE, MFShutdown, MFStartup,
    MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, MFT_MESSAGE_NOTIFY_START_OF_STREAM, MFT_OUTPUT_DATA_BUFFER, MFT_OUTPUT_STREAM_PROVIDES_SAMPLES,
    MFVideoFormat_H264, MFVideoFormat_NV12, MFVideoInterlace_Progressive,
};
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance, CoIncrementMTAUsage};

use crate::nv12::{self, Nv12};

fn err(what: &str) -> impl FnOnce(windows::core::Error) -> VideoError + '_ {
    move |e| VideoError(format!("Media Foundation: {what}: {e}"))
}

/// Keeps COM's multithreaded apartment for the process, without joining
/// any thread to it: threads in no apartment use it implicitly, and a
/// thread in a single-threaded one (winit's, which OLE needs for drag and
/// drop) keeps it, the decoder working in either.
fn com() -> Result<(), VideoError> {
    static MTA: OnceLock<Result<(), String>> = OnceLock::new();
    // SAFETY: no arguments; the cookie is kept for the process's life.
    MTA.get_or_init(|| unsafe { CoIncrementMTAUsage() }.map(drop).map_err(|e| e.to_string()))
        .clone()
        .map_err(|e| VideoError(format!("COM: {e}")))
}

/// One window's decoder, at one size.
pub struct Decoder {
    width: u32,
    height: u32,
    mft: IMFTransform,
    /// The output picture's layout: its stride and rows (the decoder pads
    /// to whole macroblocks).
    pitch: usize,
    rows: usize,
    /// Bytes an output sample needs, if the decoder wants them made for it.
    out_size: Option<u32>,
    /// The next input's timestamp (100 ns units; the decoder wants some).
    time: i64,
    /// Last, so the decoder is released before Media Foundation stops.
    _started: Started,
}

/// Media Foundation started (counted: it stops at the last stop).
struct Started;

impl Started {
    fn new() -> Result<Self, VideoError> {
        // SAFETY: balanced by the drop.
        unsafe { MFStartup(MF_VERSION, MFSTARTUP_LITE) }.map_err(err("start"))?;
        Ok(Started)
    }
}

impl Drop for Started {
    fn drop(&mut self) {
        // SAFETY: balances `new`'s MFStartup.
        let _ = unsafe { MFShutdown() };
    }
}

// SAFETY: Microsoft's H.264 decoder is free-threaded (ThreadingModel Both)
// and this decoder is used by one thread at a time.
unsafe impl Send for Decoder {}

impl Decoder {
    pub fn new(width: u32, height: u32) -> Result<Self, VideoError> {
        com()?;
        let started = Started::new()?;
        // SAFETY: see the file's header.
        unsafe {
            let mft: IMFTransform =
                CoCreateInstance(&CLSID_MSH264DecoderMFT, None, CLSCTX_INPROC_SERVER).map_err(err("the H.264 decoder"))?;
            if let Ok(attributes) = mft.GetAttributes() {
                attributes.SetUINT32(&MF_LOW_LATENCY, 1).map_err(err("low latency"))?;
            }
            let input: IMFMediaType = MFCreateMediaType().map_err(err("a media type"))?;
            input.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video).map_err(err("the input type"))?;
            input.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264).map_err(err("the input type"))?;
            input.SetUINT64(&MF_MT_FRAME_SIZE, (u64::from(width) << 32) | u64::from(height)).map_err(err("the input type"))?;
            input.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32).map_err(err("the input type"))?;
            mft.SetInputType(0, &input, 0).map_err(err("set the input type"))?;
            let mut dec = Self { width, height, mft, pitch: 0, rows: 0, out_size: None, time: 0, _started: started };
            dec.output_type()?;
            dec.mft.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0).map_err(err("begin streaming"))?;
            dec.mft.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0).map_err(err("start the stream"))?;
            Ok(dec)
        }
    }

    /// Picks NV12 out and learns its layout (again after a stream change).
    fn output_type(&mut self) -> Result<(), VideoError> {
        // SAFETY: see the file's header.
        unsafe {
            for i in 0.. {
                let t = self.mft.GetOutputAvailableType(0, i).map_err(err("no NV12 output"))?;
                if t.GetGUID(&MF_MT_SUBTYPE).ok() != Some(MFVideoFormat_NV12) {
                    continue;
                }
                self.mft.SetOutputType(0, &t, 0).map_err(err("set the output type"))?;
                let size = t.GetUINT64(&MF_MT_FRAME_SIZE).unwrap_or((u64::from(self.width) << 32) | u64::from(self.height));
                let (w, h) = ((size >> 32) as usize, (size & 0xffff_ffff) as usize);
                // A negative stride is bottom-up, which NV12 never is.
                self.pitch = t.GetUINT32(&MF_MT_DEFAULT_STRIDE).map(|s| s as i32).ok().filter(|s| *s > 0).map_or(w, |s| s as usize);
                self.rows = h;
                let info = self.mft.GetOutputStreamInfo(0).map_err(err("the output's needs"))?;
                self.out_size = (info.dwFlags & MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32 == 0)
                    .then_some(info.cbSize.max((self.pitch * h * 3 / 2) as u32));
                return Ok(());
            }
        }
        unreachable!()
    }

    pub fn decode(&mut self, access_unit: &[u8], out: &mut Vec<u8>) -> Result<(), VideoError> {
        // SAFETY: see the file's header.
        unsafe {
            let buffer = MFCreateMemoryBuffer(access_unit.len() as u32).map_err(err("an input buffer"))?;
            let mut data = std::ptr::null_mut();
            buffer.Lock(&mut data, None, None).map_err(err("lock the input"))?;
            std::ptr::copy_nonoverlapping(access_unit.as_ptr(), data, access_unit.len());
            buffer.Unlock().map_err(err("unlock the input"))?;
            buffer.SetCurrentLength(access_unit.len() as u32).map_err(err("the input's length"))?;
            let sample = MFCreateSample().map_err(err("an input sample"))?;
            sample.AddBuffer(&buffer).map_err(err("an input sample"))?;
            sample.SetSampleTime(self.time).map_err(err("the input's time"))?;
            self.time += 166_667;
            self.mft.ProcessInput(0, &sample, 0).map_err(err("decode"))?;
            // A stream change (the first picture's real format) asks for
            // the output type again, then gives the picture.
            for _ in 0..2 {
                match self.output(out) {
                    Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => self.output_type()?,
                    Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => {
                        return Err(VideoError("the decoder held the picture back (a frame of latency)".into()));
                    }
                    Err(e) => return Err(err("the picture")(e)),
                    Ok(result) => return result,
                }
            }
            Err(VideoError("Media Foundation: the stream changed twice for one picture".into()))
        }
    }

    /// Takes the decoder's picture into `out`.
    unsafe fn output(&mut self, out: &mut Vec<u8>) -> windows::core::Result<Result<(), VideoError>> {
        // SAFETY: see the file's header; the output's sample and events are
        // taken back out of their `ManuallyDrop`s whatever happens.
        unsafe {
            let given = match self.out_size {
                Some(size) => {
                    let sample = MFCreateSample()?;
                    sample.AddBuffer(&MFCreateMemoryBuffer(size)?)?;
                    Some(sample)
                }
                None => None,
            };
            let mut buffers = [MFT_OUTPUT_DATA_BUFFER {
                dwStreamID: 0,
                pSample: ManuallyDrop::new(given),
                dwStatus: 0,
                pEvents: ManuallyDrop::new(None),
            }];
            let mut status = 0;
            let done = self.mft.ProcessOutput(0, &mut buffers, &mut status);
            let sample: Option<IMFSample> = ManuallyDrop::take(&mut buffers[0].pSample);
            drop(ManuallyDrop::take(&mut buffers[0].pEvents));
            done?;
            let Some(sample) = sample else { return Ok(Err(VideoError("Media Foundation: no picture".into()))) };
            let buffer = sample.ConvertToContiguousBuffer()?;
            let (mut data, mut len) = (std::ptr::null_mut(), 0u32);
            buffer.Lock(&mut data, None, Some(&mut len))?;
            let picture = std::slice::from_raw_parts(data, len as usize);
            let ok = nv12::to_bgrx(
                &Nv12 { data: picture, pitch: self.pitch, chroma_offset: self.pitch * self.rows },
                self.width as usize,
                self.height as usize,
                out,
            );
            buffer.Unlock()?;
            Ok(if ok { Ok(()) } else { Err(VideoError(format!("Media Foundation: a picture of {len} bytes, too small for the window"))) })
        }
    }
}
