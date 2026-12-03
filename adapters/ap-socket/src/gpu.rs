//! GPU buffers as the host reads them (AP draft 11). Apps' dmabufs are
//! imported through EGL into an OpenGL ES context on the render node, and the
//! rectangles a commit names are read back with `glReadPixels`: the GPU
//! detiles and decompresses them and the CPU gets only what changed, from
//! cached memory. (Mapping a linear dmabuf and reading it with the CPU runs
//! at 100–300 MB/s on amdgpu, so a 4K picture took 123 ms; docs/upstream.md.)
//!
//! The context is made current for each read and released after, so any
//! thread may read (one at a time: the caller holds a lock). Imports are made
//! on a buffer's first read and kept until it's removed; GL objects can only
//! be deleted with the context current, so a dropped import goes to a bin
//! emptied at the next read.

use std::{
    ffi::{CStr, c_char, c_void},
    os::fd::{AsRawFd, OwnedFd},
    path::PathBuf,
    sync::{Arc, Mutex},
};

use glow::HasContext;
use khronos_egl as egl;
use pw_proto::{
    ap::{GpuBuffer, GpuFormat, MAX_GPU_LAYOUTS},
    common::PixelFormat,
};

type Egl = egl::DynamicInstance<egl::EGL1_5>;

const PLATFORM_DEVICE: egl::Enum = 0x313F;
const PLATFORM_SURFACELESS: egl::Enum = 0x31DD;
const DRM_RENDER_NODE_FILE: egl::Int = 0x3377;
const LINUX_DMA_BUF: egl::Enum = 0x3270;
const LINUX_DRM_FOURCC: egl::Attrib = 0x3271;
/// Per plane: fd, offset, pitch, modifier low and high (EGL_EXT_image_dma_buf_import(_modifiers)).
const PLANE_ATTRIBS: [[egl::Attrib; 5]; 4] = [
    [0x3272, 0x3273, 0x3274, 0x3443, 0x3444],
    [0x3275, 0x3276, 0x3277, 0x3445, 0x3446],
    [0x3278, 0x3279, 0x327A, 0x3447, 0x3448],
    [0x3440, 0x3441, 0x3442, 0x3449, 0x344A],
];
const GL_BGRA: u32 = 0x80E1;

/// DRM fourccs: XRGB8888 and ARGB8888 are BGRX and BGRA bytes in memory.
const XR24: u32 = u32::from_le_bytes(*b"XR24");
const AR24: u32 = u32::from_le_bytes(*b"AR24");

fn fourcc(format: PixelFormat) -> u32 {
    match format {
        PixelFormat::Bgrx8888 => XR24,
        PixelFormat::Bgra8888Premultiplied => AR24,
    }
}

type QueryDevices = unsafe extern "system" fn(egl::Int, *mut *mut c_void, *mut egl::Int) -> egl::Boolean;
type QueryDeviceString = unsafe extern "system" fn(*mut c_void, egl::Int) -> *const c_char;
type QueryFormats = unsafe extern "system" fn(*mut c_void, egl::Int, *mut egl::Int, *mut egl::Int) -> egl::Boolean;
type QueryModifiers =
    unsafe extern "system" fn(*mut c_void, egl::Int, egl::Int, *mut u64, *mut egl::Boolean, *mut egl::Int) -> egl::Boolean;
type ImageTargetTexture = unsafe extern "system" fn(u32, *mut c_void);
/// What `eglGetProcAddress` gives.
type Proc = extern "system" fn();

/// The render node GPU buffers are read on: `$PW_RENDER_NODE`, else the
/// first `/dev/dri/renderD*`. (The Wayland bridge picks its clients' device
/// by the same rule.)
pub fn render_node() -> Option<PathBuf> {
    if let Some(node) = std::env::var_os("PW_RENDER_NODE") {
        return Some(node.into());
    }
    let mut nodes: Vec<PathBuf> = std::fs::read_dir("/dev/dri")
        .ok()?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.starts_with("renderD")))
        .collect();
    nodes.sort();
    nodes.into_iter().next()
}

/// An imported buffer's EGL image and the GL objects reading it.
pub struct Imported {
    image: egl::Image,
    texture: glow::NativeTexture,
    framebuffer: glow::NativeFramebuffer,
    bin: Bin,
}

type Bin = Arc<Mutex<Vec<(egl::Image, glow::NativeTexture, glow::NativeFramebuffer)>>>;

impl Drop for Imported {
    fn drop(&mut self) {
        self.bin.lock().unwrap().push((self.image, self.texture, self.framebuffer));
    }
}

// SAFETY: an EGL image is a handle any thread may name; it's only used with
// the reader's context current (see `Gpu`).
#[allow(unsafe_code)]
unsafe impl Send for Imported {}

/// A GPU buffer an app shared: its description and handles, imported on its
/// first read.
pub struct Held {
    pub desc: GpuBuffer,
    pub fds: Vec<OwnedFd>,
    pub imported: Option<Imported>,
}

/// The reader: an EGL display and a GLES context on the render node.
pub struct Gpu {
    egl: Egl,
    display: egl::Display,
    context: egl::Context,
    gl: glow::Context,
    image_target_texture: ImageTargetTexture,
    /// `glReadPixels` gives BGRA bytes (else RGBA, swapped after).
    bgra: bool,
    formats: Vec<GpuFormat>,
    bin: Bin,
}

// SAFETY: the context is current on a thread only for the length of one call
// made through `&mut self` (released before it returns), so moving the
// reader between threads never leaves it current on two.
#[allow(unsafe_code)]
unsafe impl Send for Gpu {}

impl Gpu {
    /// Opens the render node's EGL display and a context. Fails where there's
    /// no GPU, no EGL, or no dmabuf import.
    #[allow(unsafe_code)]
    pub fn new() -> Result<Gpu, String> {
        // SAFETY: loads the system's libEGL, which implements the EGL API.
        let egl = unsafe { Egl::load_required() }.map_err(|e| format!("no EGL: {e}"))?;
        let display = Self::display(&egl)?;
        egl.initialize(display).map_err(|e| format!("eglInitialize: {e}"))?;
        match Self::context(&egl, display) {
            Ok((context, gl, image_target_texture, bgra, formats)) => {
                Ok(Gpu { egl, display, context, gl, image_target_texture, bgra, formats, bin: Bin::default() })
            }
            Err(e) => {
                let _ = egl.terminate(display);
                Err(e)
            }
        }
    }

    /// The render node's display (EGL_EXT_platform_device), else Mesa's surfaceless platform.
    #[allow(unsafe_code)]
    fn display(egl: &Egl) -> Result<egl::Display, String> {
        let node = render_node();
        let client = egl.query_string(None, egl::EXTENSIONS).map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
        if let Some(node) = &node
            && client.contains("EGL_EXT_platform_device")
            && client.contains("EGL_EXT_device_enumeration")
            && let (Some(query), Some(name)) = (egl.get_proc_address("eglQueryDevicesEXT"), egl.get_proc_address("eglQueryDeviceStringEXT"))
        {
            // SAFETY: the extensions are present, so these are their entry points.
            let (query, name) =
                unsafe { (std::mem::transmute::<Proc, QueryDevices>(query), std::mem::transmute::<Proc, QueryDeviceString>(name)) };
            let mut devices = [std::ptr::null_mut(); 16];
            let mut count = 0;
            // SAFETY: room for 16 devices; `count` says how many were written.
            if unsafe { query(16, devices.as_mut_ptr(), &mut count) } == egl::TRUE {
                for &device in &devices[..count.clamp(0, 16) as usize] {
                    // SAFETY: a device EGL just listed; the string (if any) is EGL's, NUL-terminated.
                    let path = unsafe { name(device, DRM_RENDER_NODE_FILE) };
                    if !path.is_null() && unsafe { CStr::from_ptr(path) }.to_bytes() == node.as_os_str().as_encoded_bytes() {
                        // SAFETY: a listed device, with an empty attribute list.
                        return unsafe { egl.get_platform_display(PLATFORM_DEVICE, device, &[egl::ATTRIB_NONE]) }
                            .map_err(|e| format!("EGL display: {e}"));
                    }
                }
            }
        }
        if client.contains("EGL_MESA_platform_surfaceless") {
            // SAFETY: the surfaceless platform takes no native display.
            return unsafe { egl.get_platform_display(PLATFORM_SURFACELESS, std::ptr::null_mut(), &[egl::ATTRIB_NONE]) }
                .map_err(|e| format!("EGL display: {e}"));
        }
        Err(format!("no EGL display for {node:?}"))
    }

    /// A context on the display, its GL, and what it reads.
    #[allow(unsafe_code, clippy::type_complexity)]
    fn context(
        egl: &Egl,
        display: egl::Display,
    ) -> Result<(egl::Context, glow::Context, ImageTargetTexture, bool, Vec<GpuFormat>), String> {
        let extensions = egl.query_string(Some(display), egl::EXTENSIONS).map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
        for needed in [
            "EGL_EXT_image_dma_buf_import",
            "EGL_EXT_image_dma_buf_import_modifiers",
            "EGL_KHR_surfaceless_context",
            "EGL_KHR_no_config_context",
        ] {
            if !extensions.split(' ').any(|e| e == needed) {
                return Err(format!("EGL lacks {needed}"));
            }
        }
        egl.bind_api(egl::OPENGL_ES_API).map_err(|e| format!("eglBindAPI: {e}"))?;
        // SAFETY: EGL_NO_CONFIG_KHR (null) is valid with EGL_KHR_no_config_context.
        let no_config = unsafe { egl::Config::from_ptr(std::ptr::null_mut()) };
        let context = egl
            .create_context(display, no_config, None, &[egl::CONTEXT_MAJOR_VERSION, 3, egl::NONE])
            .map_err(|e| format!("eglCreateContext: {e}"))?;
        egl.make_current(display, None, None, Some(context)).map_err(|e| format!("eglMakeCurrent: {e}"))?;
        // SAFETY: the context is current; names resolve through EGL.
        let gl = unsafe {
            glow::Context::from_loader_function(|name| egl.get_proc_address(name).map_or(std::ptr::null(), |f| f as *const c_void))
        };
        let (Some(target), Some(formats), Some(modifiers)) = (
            egl.get_proc_address("glEGLImageTargetTexture2DOES"),
            egl.get_proc_address("eglQueryDmaBufFormatsEXT"),
            egl.get_proc_address("eglQueryDmaBufModifiersEXT"),
        ) else {
            let _ = egl.make_current(display, None, None, None);
            let _ = egl.destroy_context(display, context);
            return Err("no dmabuf import entry points".into());
        };
        // SAFETY: the extensions checked above define these entry points.
        let (image_target_texture, query_formats, query_modifiers) = unsafe {
            (
                std::mem::transmute::<Proc, ImageTargetTexture>(target),
                std::mem::transmute::<Proc, QueryFormats>(formats),
                std::mem::transmute::<Proc, QueryModifiers>(modifiers),
            )
        };
        let bgra = gl.supported_extensions().contains("GL_EXT_read_format_bgra");
        let formats = Self::query(display, query_formats, query_modifiers);
        let _ = egl.make_current(display, None, None, None);
        if formats.is_empty() {
            let _ = egl.destroy_context(display, context);
            return Err("EGL imports neither XRGB8888 nor ARGB8888 dmabufs".into());
        }
        Ok((context, gl, image_target_texture, bgra, formats))
    }

    /// The formats and layouts the display imports for reading (not those
    /// only external textures can sample).
    #[allow(unsafe_code)]
    fn query(display: egl::Display, formats: QueryFormats, modifiers: QueryModifiers) -> Vec<GpuFormat> {
        let mut out = Vec::new();
        let d = display.as_ptr();
        let mut count = 0;
        // SAFETY: asking for the count only (max 0, null array).
        if unsafe { formats(d, 0, std::ptr::null_mut(), &mut count) } != egl::TRUE || count <= 0 {
            return out;
        }
        let mut codes = vec![0; count as usize];
        // SAFETY: `codes` has room for `count`.
        if unsafe { formats(d, count, codes.as_mut_ptr(), &mut count) } != egl::TRUE {
            return out;
        }
        for format in [PixelFormat::Bgrx8888, PixelFormat::Bgra8888Premultiplied] {
            let code = fourcc(format) as egl::Int;
            if !codes.contains(&code) {
                continue;
            }
            let mut n = 0;
            // SAFETY: count only.
            if unsafe { modifiers(d, code, 0, std::ptr::null_mut(), std::ptr::null_mut(), &mut n) } != egl::TRUE || n <= 0 {
                continue;
            }
            let mut mods = vec![0u64; n as usize];
            let mut external = vec![0; n as usize];
            // SAFETY: both arrays have room for `n`.
            if unsafe { modifiers(d, code, n, mods.as_mut_ptr(), external.as_mut_ptr(), &mut n) } != egl::TRUE {
                continue;
            }
            let layouts: Vec<u64> = mods
                .iter()
                .zip(&external)
                .take(n.max(0) as usize)
                .filter(|(_, ext)| **ext == egl::FALSE)
                .map(|(m, _)| *m)
                .take(MAX_GPU_LAYOUTS)
                .collect();
            if !layouts.is_empty() {
                out.push(GpuFormat { format, layouts });
            }
        }
        out
    }

    /// The formats and layouts this reader reads, for apps' Welcome.
    pub fn formats(&self) -> &[GpuFormat] {
        &self.formats
    }

    /// Reads `[x, y, width, height]` of the buffer into `dst` (rows packed,
    /// the buffer's format), importing it first if it's new.
    pub fn read(&mut self, held: &mut Held, rect: [u32; 4], dst: &mut [u8]) -> Result<(), String> {
        let [x, y, w, h] = rect;
        let d = &held.desc;
        if x.checked_add(w).is_none_or(|e| e > d.width) || y.checked_add(h).is_none_or(|e| e > d.height) {
            return Err(format!("{w}x{h} at ({x}, {y}) is outside the {}x{} buffer", d.width, d.height));
        }
        if dst.len() != w as usize * h as usize * 4 {
            return Err("staging size".into());
        }
        self.egl.make_current(self.display, None, None, Some(self.context)).map_err(|e| format!("eglMakeCurrent: {e}"))?;
        let result = self.read_current(held, rect, dst);
        let _ = self.egl.make_current(self.display, None, None, None);
        result
    }

    #[allow(unsafe_code)]
    fn read_current(&mut self, held: &mut Held, [x, y, w, h]: [u32; 4], dst: &mut [u8]) -> Result<(), String> {
        self.empty_bin();
        if held.imported.is_none() {
            held.imported = Some(self.import(&held.desc, &held.fds)?);
        }
        let imported = held.imported.as_ref().expect("just imported");
        let gl = &self.gl;
        // SAFETY: the context is current; `dst` holds exactly w*h*4 bytes
        // (checked by `read`), and rows of 4-byte pixels need no padding.
        unsafe {
            gl.bind_framebuffer(glow::FRAMEBUFFER, Some(imported.framebuffer));
            gl.pixel_store_i32(glow::PACK_ALIGNMENT, 4);
            let format = if self.bgra { GL_BGRA } else { glow::RGBA };
            gl.read_pixels(x as i32, y as i32, w as i32, h as i32, format, glow::UNSIGNED_BYTE, glow::PixelPackData::Slice(Some(dst)));
            gl.bind_framebuffer(glow::FRAMEBUFFER, None);
            match gl.get_error() {
                glow::NO_ERROR => {}
                e => return Err(format!("glReadPixels: {e:#x}")),
            }
        }
        if !self.bgra {
            for px in dst.as_chunks_mut::<4>().0 {
                px.swap(0, 2);
            }
        }
        Ok(())
    }

    /// Imports a dmabuf as an EGL image bound to a texture and a framebuffer.
    #[allow(unsafe_code)]
    fn import(&self, desc: &GpuBuffer, fds: &[OwnedFd]) -> Result<Imported, String> {
        if fds.len() != desc.planes.len() || desc.planes.len() > PLANE_ATTRIBS.len() {
            return Err("a GPU buffer's planes and handles don't match".into());
        }
        let mut attribs: Vec<egl::Attrib> = vec![
            egl::WIDTH as egl::Attrib,
            desc.width as egl::Attrib,
            egl::HEIGHT as egl::Attrib,
            desc.height as egl::Attrib,
            LINUX_DRM_FOURCC,
            fourcc(desc.format) as egl::Attrib,
        ];
        for ((plane, fd), names) in desc.planes.iter().zip(fds).zip(PLANE_ATTRIBS) {
            attribs.extend_from_slice(&[
                names[0],
                fd.as_raw_fd() as egl::Attrib,
                names[1],
                plane.offset as egl::Attrib,
                names[2],
                plane.stride as egl::Attrib,
                names[3],
                (desc.layout & 0xffff_ffff) as egl::Attrib,
                names[4],
                (desc.layout >> 32) as egl::Attrib,
            ]);
        }
        attribs.push(egl::ATTRIB_NONE);
        // SAFETY: EGL_NO_CONTEXT and no client buffer, as dmabuf import requires;
        // the descriptors stay open for the call (EGL takes its own references).
        let image = self
            .egl
            .create_image(
                self.display,
                unsafe { egl::Context::from_ptr(egl::NO_CONTEXT) },
                LINUX_DMA_BUF,
                unsafe { egl::ClientBuffer::from_ptr(std::ptr::null_mut()) },
                &attribs,
            )
            .map_err(|e| format!("importing a {}x{} GPU buffer: {e}", desc.width, desc.height))?;
        let gl = &self.gl;
        // SAFETY: the context is current (we're inside `read`); the image is live.
        unsafe {
            let texture = gl.create_texture().map_err(|e| format!("texture: {e}"))?;
            gl.bind_texture(glow::TEXTURE_2D, Some(texture));
            (self.image_target_texture)(glow::TEXTURE_2D, image.as_ptr());
            gl.bind_texture(glow::TEXTURE_2D, None);
            let framebuffer = gl.create_framebuffer().map_err(|e| format!("framebuffer: {e}"))?;
            gl.bind_framebuffer(glow::FRAMEBUFFER, Some(framebuffer));
            gl.framebuffer_texture_2d(glow::FRAMEBUFFER, glow::COLOR_ATTACHMENT0, glow::TEXTURE_2D, Some(texture), 0);
            let status = gl.check_framebuffer_status(glow::FRAMEBUFFER);
            gl.bind_framebuffer(glow::FRAMEBUFFER, None);
            let imported = Imported { image, texture, framebuffer, bin: self.bin.clone() };
            if status != glow::FRAMEBUFFER_COMPLETE {
                return Err(format!("a GPU buffer that can't be read ({status:#x})"));
            }
            Ok(imported)
        }
    }

    /// Deletes dropped imports' objects (the context is current).
    #[allow(unsafe_code)]
    fn empty_bin(&self) {
        for (image, texture, framebuffer) in std::mem::take(&mut *self.bin.lock().unwrap()) {
            // SAFETY: the context is current and nothing uses these any more.
            unsafe {
                self.gl.delete_framebuffer(framebuffer);
                self.gl.delete_texture(texture);
            }
            let _ = self.egl.destroy_image(self.display, image);
        }
    }
}

impl Drop for Gpu {
    fn drop(&mut self) {
        if self.egl.make_current(self.display, None, None, Some(self.context)).is_ok() {
            self.empty_bin();
            let _ = self.egl.make_current(self.display, None, None, None);
        }
        let _ = self.egl.destroy_context(self.display, self.context);
        let _ = self.egl.terminate(self.display);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pw_proto::ap::GpuPlane;
    use std::{fs::File, os::unix::fs::FileExt};

    /// A linear dmabuf over a memfd holding `pixels` (via /dev/udmabuf), or
    /// None where that isn't available.
    #[allow(unsafe_code)]
    fn udmabuf(pixels: &[u8]) -> Option<OwnedFd> {
        use rustix::fs::{MemfdFlags, SealFlags};
        let size = pixels.len().next_multiple_of(4096);
        let memfd = rustix::fs::memfd_create("gpu-test", MemfdFlags::CLOEXEC | MemfdFlags::ALLOW_SEALING).ok()?;
        let file = File::from(memfd);
        file.set_len(size as u64).ok()?;
        file.write_all_at(pixels, 0).ok()?;
        rustix::fs::fcntl_add_seals(&file, SealFlags::SHRINK).ok()?;
        let dev = File::options().read(true).write(true).open("/dev/udmabuf").ok()?;
        #[repr(C)]
        struct Create {
            memfd: u32,
            flags: u32,
            offset: u64,
            size: u64,
        }
        let create = Create { memfd: file.as_raw_fd() as u32, flags: 1, offset: 0, size: size as u64 };
        // UDMABUF_CREATE = _IOW('u', 0x42, struct udmabuf_create)
        const UDMABUF_CREATE: u64 = (1 << 30) | ((size_of::<Create>() as u64) << 16) | ((b'u' as u64) << 8) | 0x42;
        // SAFETY: the ioctl reads `create` and returns a new descriptor (or -1).
        let fd = unsafe { libc_ioctl(dev.as_raw_fd(), UDMABUF_CREATE, &create as *const Create as *const c_void) };
        // SAFETY: a descriptor the kernel just made for us.
        (fd >= 0).then(|| unsafe { <OwnedFd as std::os::fd::FromRawFd>::from_raw_fd(fd) })
    }

    #[allow(unsafe_code)]
    unsafe extern "C" {
        #[link_name = "ioctl"]
        fn libc_ioctl(fd: i32, request: u64, arg: *const c_void) -> i32;
    }

    #[test]
    fn reads_rectangles_of_a_linear_buffer() {
        let Ok(mut gpu) = Gpu::new() else { return eprintln!("skipped: no GPU") };
        let bgrx = gpu.formats().iter().find(|f| f.format == PixelFormat::Bgrx8888).cloned();
        let Some(bgrx) = bgrx.filter(|f| f.layouts.contains(&0)) else { return eprintln!("skipped: no linear XRGB8888") };
        assert!(!bgrx.layouts.is_empty());
        // 64x32 pixels, a 512-byte pitch (amdgpu wants 256-byte multiples): each pixel (x, y, x ^ y, 0).
        let (w, h, pitch) = (64u32, 32u32, 512usize);
        let mut pixels = vec![0u8; pitch * h as usize];
        for y in 0..h as usize {
            for x in 0..w as usize {
                pixels[y * pitch + x * 4..][..4].copy_from_slice(&[x as u8, y as u8, (x ^ y) as u8, 0]);
            }
        }
        let Some(fd) = udmabuf(&pixels) else { return eprintln!("skipped: no /dev/udmabuf") };
        let desc = GpuBuffer {
            width: w,
            height: h,
            format: PixelFormat::Bgrx8888,
            layout: 0,
            planes: vec![GpuPlane { offset: 0, stride: pitch as u32 }],
        };
        let mut held = Held { desc, fds: vec![fd], imported: None };
        let mut dst = vec![0; 5 * 3 * 4];
        gpu.read(&mut held, [10, 20, 5, 3], &mut dst).unwrap();
        for row in 0..3 {
            for col in 0..5 {
                let (x, y) = (10 + col, 20 + row);
                assert_eq!(&dst[(row * 5 + col) * 4..][..3], &[x as u8, y as u8, (x ^ y) as u8], "pixel ({x}, {y})");
            }
        }
        assert!(held.imported.is_some(), "kept for the next read");
        let mut dst = vec![0; 4];
        assert!(gpu.read(&mut held, [64, 0, 1, 1], &mut dst).is_err(), "outside the buffer");
        drop(held);
        assert_eq!(gpu.bin.lock().unwrap().len(), 1, "binned until the next read");
    }

    /// What reading costs (run by hand: `cargo test -p pw-ap-socket --release
    /// -- --ignored --nocapture read_costs`): p50 over 50 reads of a 4K
    /// linear buffer, whole, a quarter of its rows, and a line of text.
    #[test]
    #[ignore]
    fn read_costs() {
        let Ok(mut gpu) = Gpu::new() else { return eprintln!("skipped: no GPU") };
        let (w, h) = (3840u32, 2160u32);
        let Some(fd) = udmabuf(&vec![0x55; (w * h * 4) as usize]) else { return eprintln!("skipped: no /dev/udmabuf") };
        let desc = GpuBuffer {
            width: w,
            height: h,
            format: PixelFormat::Bgrx8888,
            layout: 0,
            planes: vec![GpuPlane { offset: 0, stride: w * 4 }],
        };
        let mut held = Held { desc, fds: vec![fd], imported: None };
        for (name, rect) in [("whole", [0, 0, w, h]), ("quarter", [0, 0, w, h / 4]), ("line", [0, 1000, w, 40])] {
            let mut dst = vec![0; rect[2] as usize * rect[3] as usize * 4];
            let mut times: Vec<_> = (0..50)
                .map(|_| {
                    let t = std::time::Instant::now();
                    gpu.read(&mut held, rect, &mut dst).unwrap();
                    t.elapsed()
                })
                .collect();
            times.sort();
            eprintln!("{name}: p50 {:?}, p95 {:?}", times[25], times[47]);
        }
    }
}
