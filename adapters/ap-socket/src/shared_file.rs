//! One shared buffer as the host reads it. A buffer sealed against shrinking
//! (libap's and many toolkits' memfds) can't be truncated under us, so it's
//! mapped and read at memory speed. Anything else is read with `pread`,
//! which reports a read past the end as an error where a mapping would
//! fault (SIGBUS) if the app shrank the file. Either way, reading past the
//! end is an error, never a crash.

use std::{
    ffi::c_void,
    fs::File,
    io,
    os::{fd::OwnedFd, unix::fs::FileExt},
    ptr,
};

use rustix::{
    fs::SealFlags,
    mm::{MapFlags, ProtFlags},
};

pub struct SharedFile {
    file: File,
    /// The mapping of a sealed buffer, remapped when the file grows.
    map: Option<Mapping>,
    sealed: bool,
}

/// A read-only shared mapping, unmapped on drop.
struct Mapping {
    ptr: *mut c_void,
    len: usize,
}

// SAFETY: the mapping is only read through `SharedFile::read_at`, which copies
// out of it; the pointer is never handed out.
#[allow(unsafe_code)]
unsafe impl Send for Mapping {}

impl Drop for Mapping {
    fn drop(&mut self) {
        // SAFETY: `ptr..ptr+len` is a mapping this value made and nothing else frees.
        #[allow(unsafe_code)]
        unsafe {
            let _ = rustix::mm::munmap(self.ptr, self.len);
        }
    }
}

impl SharedFile {
    pub fn new(fd: OwnedFd) -> Self {
        let file = File::from(fd);
        let sealed = rustix::fs::fcntl_get_seals(&file).is_ok_and(|s| s.contains(SealFlags::SHRINK));
        Self { file, map: None, sealed }
    }

    /// Another descriptor of the same memory (to pass the buffer on).
    pub fn duplicate(&self) -> io::Result<OwnedFd> {
        Ok(OwnedFd::from(self.file.try_clone()?))
    }

    /// Whether reads come from a mapping (the buffer is sealed against shrinking).
    pub fn is_mapped(&self) -> bool {
        self.sealed
    }

    /// Fills `dst` from `offset` bytes into the buffer.
    pub fn read_at(&mut self, offset: u64, dst: &mut [u8]) -> io::Result<()> {
        let end = offset.checked_add(dst.len() as u64).ok_or_else(|| io::Error::other("offset overflows"))?;
        if self.sealed {
            if self.map.as_ref().is_none_or(|m| (m.len as u64) < end) {
                self.remap()?;
            }
            if let Some(map) = self.map.as_ref().filter(|m| m.len as u64 >= end) {
                // SAFETY: `offset..end` lies inside the mapping, which stays
                // valid because the file can't shrink (sealed). The app may
                // write while we copy; that only garbles its own window.
                #[allow(unsafe_code)]
                unsafe {
                    ptr::copy_nonoverlapping(map.ptr.cast::<u8>().add(offset as usize), dst.as_mut_ptr(), dst.len());
                }
                return Ok(());
            }
        }
        self.file.read_exact_at(dst, offset)
    }

    /// Maps the whole file as it is now.
    fn remap(&mut self) -> io::Result<()> {
        let len = usize::try_from(self.file.metadata()?.len()).map_err(io::Error::other)?;
        if len == 0 {
            return Ok(());
        }
        self.map = None;
        // SAFETY: a fresh read-only shared mapping of a file we hold, owned by `Mapping`.
        #[allow(unsafe_code)]
        let ptr = unsafe { rustix::mm::mmap(ptr::null_mut(), len, ProtFlags::READ, MapFlags::SHARED, &self.file, 0)? };
        self.map = Some(Mapping { ptr, len });
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustix::fs::MemfdFlags;

    fn memfd(seal: bool, data: &[u8]) -> OwnedFd {
        let fd = rustix::fs::memfd_create("test", MemfdFlags::CLOEXEC | MemfdFlags::ALLOW_SEALING).unwrap();
        let f = File::from(fd);
        f.write_all_at(data, 0).unwrap();
        if seal {
            rustix::fs::fcntl_add_seals(&f, SealFlags::SHRINK).unwrap();
        }
        f.into()
    }

    #[test]
    fn sealed_buffers_are_mapped_others_read() {
        for seal in [true, false] {
            let mut s = SharedFile::new(memfd(seal, &[1, 2, 3, 4, 5]));
            assert_eq!(s.is_mapped(), seal);
            let mut out = [0; 3];
            s.read_at(1, &mut out).unwrap();
            assert_eq!(out, [2, 3, 4]);
            assert!(s.read_at(3, &mut out).is_err(), "past the end");
        }
    }

    #[test]
    fn a_grown_buffer_is_remapped() {
        let fd = memfd(true, &[1; 4]);
        let file = File::from(fd.try_clone().unwrap());
        let mut s = SharedFile::new(fd);
        let mut out = [0; 4];
        s.read_at(0, &mut out).unwrap();
        file.write_all_at(&[9; 4], 4).unwrap();
        s.read_at(4, &mut out).unwrap();
        assert_eq!(out, [9; 4]);
    }

    #[test]
    fn an_unsealed_buffer_that_shrinks_is_an_error_not_a_crash() {
        let fd = memfd(false, &[1; 4096]);
        let file = File::from(fd.try_clone().unwrap());
        let mut s = SharedFile::new(fd);
        file.set_len(10).unwrap();
        assert!(s.read_at(100, &mut [0; 8]).is_err());
    }
}
