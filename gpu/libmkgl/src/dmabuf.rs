// SPDX-License-Identifier: Apache-2.0
//! Textures that go from one process to another as dma-bufs, and the fences
//! that tell when they are drawn
//!
//! Everything here works on the EGL display and context that are current.

use std::ffi::{c_int, c_void};
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, IntoRawFd, OwnedFd};
use std::ptr::null_mut;

use crate::egl::{self, Egl, Handle};
use crate::gl::{Gl, TEXTURE_2D};
use crate::library;

const GL_TEXTURE_2D: u32 = 0x30B1;
const LINUX_DMA_BUF: u32 = 0x3270;
const WIDTH: c_int = 0x3057;
const HEIGHT: c_int = 0x3056;
const LINUX_DRM_FOURCC: c_int = 0x3271;
const PLANE_FD: [c_int; PLANES] = [0x3272, 0x3275, 0x3278, 0x3440];
const PLANE_MODIFIER: [c_int; PLANES] = [0x3443, 0x3445, 0x3447, 0x3449];
const MODIFIER_INVALID: u64 = 0x00ff_ffff_ffff_ffff;
const SYNC_NATIVE_FENCE: u32 = 0x3144;
const SYNC_NATIVE_FENCE_FD: c_int = 0x3145;

pub const PLANES: usize = 4;

library! {
    Functions {
        fn eglCreateImageKHR(Handle, Handle, u32, Handle, *const c_int) -> Handle;
        fn eglDestroyImageKHR(Handle, Handle) -> u32;
        fn eglExportDMABUFImageQueryMESA(
            Handle, Handle, *mut c_int, *mut c_int, *mut u64,
        ) -> u32;
        fn eglExportDMABUFImageMESA(Handle, Handle, *mut c_int, *mut c_int, *mut c_int) -> u32;
        fn glEGLImageTargetTexture2DOES(u32, Handle);
        fn eglCreateSyncKHR(Handle, u32, *const c_int) -> Handle;
        fn eglDestroySyncKHR(Handle, Handle) -> u32;
        fn eglWaitSyncKHR(Handle, Handle, c_int) -> c_int;
        fn eglDupNativeFenceFDANDROID(Handle, Handle) -> c_int;
    }
}

#[derive(Debug)]
pub struct Plane {
    pub fd: OwnedFd,
    pub offset: i32,
    pub stride: i32,
}

#[derive(Debug)]
pub struct DmaBuf {
    pub size: (i32, i32),
    pub fourcc: u32,
    pub modifier: u64,
    pub planes: Vec<Plane>,
}

pub struct Sharing {
    egl: Egl,
    f: Functions,
}

impl Sharing {
    pub fn new() -> io::Result<Sharing> {
        let egl = Egl::load()?;
        // SAFETY: the types are those of EGL/eglext.h
        let f = unsafe { Functions::load(egl.symbol())? };
        Ok(Sharing { egl, f })
    }

    fn display(&self) -> Handle {
        // SAFETY: no memory is involved
        unsafe { (self.egl.f.eglGetCurrentDisplay)() }
    }

    pub fn export(&self, texture: u32, size: (i32, i32)) -> io::Result<DmaBuf> {
        let display = self.display();
        let (mut fourcc, mut planes, mut modifier) = (0, 0, 0u64);
        let (mut fds, mut strides, mut offsets) = ([-1; PLANES], [0; PLANES], [0; PLANES]);
        // SAFETY: there is room for all planes, whose number is checked before
        let exported = unsafe {
            let context = (self.egl.f.eglGetCurrentContext)();
            let source = texture as usize as Handle;
            let image =
                (self.f.eglCreateImageKHR)(display, context, GL_TEXTURE_2D, source, &egl::NONE);
            if image.is_null() {
                return Err(self.egl.error("a texture is no image"));
            }
            let exported = (self.f.eglExportDMABUFImageQueryMESA)(
                display,
                image,
                &mut fourcc,
                &mut planes,
                &mut modifier,
            ) != 0
                && (1..=PLANES as c_int).contains(&planes)
                && (self.f.eglExportDMABUFImageMESA)(
                    display,
                    image,
                    fds.as_mut_ptr(),
                    strides.as_mut_ptr(),
                    offsets.as_mut_ptr(),
                ) != 0;
            (self.f.eglDestroyImageKHR)(display, image);
            exported
        };
        if !exported {
            return Err(self.egl.error("a texture cannot be exported"));
        }
        let mut result: Vec<Plane> = Vec::new();
        for i in 0..planes as usize {
            let fd = match (fds[i], result.last()) {
                // SAFETY: the export has made it, and it is ours
                (0.., _) => unsafe { OwnedFd::from_raw_fd(fds[i]) },
                // Planes of one buffer may have its descriptor only once
                (_, Some(last)) => last.fd.try_clone()?,
                _ => return Err(io::Error::other("a plane without a buffer")),
            };
            let (offset, stride) = (offsets[i], strides[i]);
            result.push(Plane { fd, offset, stride });
        }
        let (fourcc, planes) = (fourcc as u32, result);
        Ok(DmaBuf {
            size,
            fourcc,
            modifier,
            planes,
        })
    }

    /// A texture that has the buffer for its memory
    pub fn import(&self, gl: &Gl, buffer: &DmaBuf) -> io::Result<u32> {
        let (w, h) = buffer.size;
        let mut list = vec![
            WIDTH,
            w,
            HEIGHT,
            h,
            LINUX_DRM_FOURCC,
            buffer.fourcc as c_int,
        ];
        for (i, plane) in buffer.planes.iter().enumerate() {
            let first = PLANE_FD[i];
            list.extend([first, plane.fd.as_raw_fd()]);
            list.extend([first + 1, plane.offset, first + 2, plane.stride]);
            if buffer.modifier != MODIFIER_INVALID {
                let low = PLANE_MODIFIER[i];
                let (l, h) = (buffer.modifier as c_int, (buffer.modifier >> 32) as c_int);
                list.extend([low, l, low + 1, h]);
            }
        }
        list.push(egl::NONE);
        let (display, none) = (self.display(), null_mut::<c_void>());
        // SAFETY: the list has its end, and its descriptors are open
        let image = unsafe {
            (self.f.eglCreateImageKHR)(display, none, LINUX_DMA_BUF, none, list.as_ptr())
        };
        if image.is_null() {
            return Err(self.egl.error("a buffer cannot be imported"));
        }
        let texture = gl.new_texture(None);
        // SAFETY: the new texture is bound, and keeps the memory of the image
        unsafe {
            (self.f.glEGLImageTargetTexture2DOES)(TEXTURE_2D, image);
            (self.f.eglDestroyImageKHR)(display, image);
        }
        Ok(texture)
    }

    /// Readable once the GPU has done all that was asked of this context
    pub fn fence(&self, gl: &Gl) -> io::Result<OwnedFd> {
        let display = self.display();
        // SAFETY: the list has its end
        let sync = unsafe { (self.f.eglCreateSyncKHR)(display, SYNC_NATIVE_FENCE, &egl::NONE) };
        if sync.is_null() {
            return Err(self.egl.error("no fence"));
        }
        // It has a descriptor from the flush on
        gl.flush();
        // SAFETY: the sync object is ours, and so is the descriptor
        unsafe {
            let fd = (self.f.eglDupNativeFenceFDANDROID)(display, sync);
            (self.f.eglDestroySyncKHR)(display, sync);
            (fd >= 0)
                .then(|| OwnedFd::from_raw_fd(fd))
                .ok_or_else(|| self.egl.error("a fence without a descriptor"))
        }
    }

    /// Let the GPU, not us, wait before it does what comes next
    pub fn wait(&self, fence: OwnedFd) -> io::Result<()> {
        let display = self.display();
        let fd = fence.into_raw_fd();
        let list = [SYNC_NATIVE_FENCE_FD, fd, egl::NONE];
        // SAFETY: the list has its end. The descriptor is EGL's if it succeeds
        unsafe {
            let sync = (self.f.eglCreateSyncKHR)(display, SYNC_NATIVE_FENCE, list.as_ptr());
            if sync.is_null() {
                drop(OwnedFd::from_raw_fd(fd));
                return Err(self.egl.error("a fence cannot be imported"));
            }
            (self.f.eglWaitSyncKHR)(display, sync, 0);
            (self.f.eglDestroySyncKHR)(display, sync);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gl::{Frame, Image};
    use crate::headless::{Contexts, Headless};

    fn headless() -> Option<Headless> {
        Headless::new().map_err(|e| eprintln!("skipped: {e}")).ok()
    }

    #[test]
    fn another_display_sees_the_picture() {
        let (Some(from), Some(to)) = (headless(), headless()) else {
            return;
        };
        let (w, h) = (300, 200);
        let pixels: Vec<u8> = (0..w * h)
            .flat_map(|i| [(i % w) as u8, (i / w) as u8, 77, 255])
            .collect();
        let picture = Image {
            width: w,
            height: h,
            pixels,
        };
        from.make_current(null_mut());
        let sharing = Sharing::new().unwrap();
        let gl = from.gl();
        let source = gl.new_texture(Some(&picture));
        let frame = Frame::new(source, (300, 200), false, [0, 0, 300, 200]).unwrap();
        let target = gl.new_target(300, 200);
        let buffer = match sharing.export(target, (300, 200)) {
            Ok(buffer) => buffer,
            Err(e) => return eprintln!("skipped: {e}"),
        };
        // Drawn after the export, as all frames but the first are
        gl.draw_into(target, &frame);
        let fence = sharing.fence(gl).unwrap();

        to.make_current(null_mut());
        let texture = sharing.import(to.gl(), &buffer).unwrap();
        sharing.wait(fence).unwrap();
        let frame = Frame::new(texture, (300, 200), true, [0, 0, 300, 200]).unwrap();
        assert!(to.gl().read(&frame).unwrap() == picture);
    }
}
