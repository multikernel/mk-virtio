// SPDX-License-Identifier: Apache-2.0
use std::ffi::{c_char, c_int, c_void};
use std::io;
use std::ptr::null_mut;

use crate::gl::Gl;
use crate::library;

pub type Handle = *mut c_void;

pub const NONE: c_int = 0x3038;
pub const CONTEXT_MAJOR_VERSION: c_int = 0x3098;
pub const CONTEXT_MINOR_VERSION: c_int = 0x30FB;
const CONTEXT_OPENGL_PROFILE_MASK: c_int = 0x30FD;
const CONTEXT_OPENGL_CORE_PROFILE_BIT: c_int = 1;
const OPENGL_ES_API: u32 = 0x30A0;
const OPENGL_API: u32 = 0x30A2;

library! {
    pub Functions {
        fn eglBindAPI(u32) -> u32;
        fn eglChooseConfig(Handle, *const c_int, *mut Handle, c_int, *mut c_int) -> u32;
        fn eglCreateContext(Handle, Handle, Handle, *const c_int) -> Handle;
        fn eglCreateWindowSurface(Handle, Handle, Handle, *const c_int) -> Handle;
        fn eglDestroyContext(Handle, Handle) -> u32;
        fn eglDestroySurface(Handle, Handle) -> u32;
        fn eglGetConfigAttrib(Handle, Handle, c_int, *mut c_int) -> u32;
        fn eglGetCurrentContext() -> Handle;
        fn eglGetCurrentDisplay() -> Handle;
        fn eglGetCurrentSurface(c_int) -> Handle;
        fn eglGetError() -> c_int;
        fn eglGetProcAddress(*const c_char) -> Handle;
        fn eglInitialize(Handle, *mut c_int, *mut c_int) -> u32;
        fn eglMakeCurrent(Handle, Handle, Handle, Handle) -> u32;
        fn eglSwapBuffers(Handle, Handle) -> u32;
        fn eglTerminate(Handle) -> u32;
    }
}

library! {
    Platform {
        fn eglGetPlatformDisplayEXT(u32, Handle, *const c_int) -> Handle;
    }
}

pub struct Egl {
    pub f: Functions,
    platform: Platform,
}

impl Egl {
    pub fn load() -> io::Result<Egl> {
        // SAFETY: the types are those of EGL/egl.h and EGL/eglext.h
        unsafe {
            let f = Functions::load(library::open(c"libEGL.so.1")?)?;
            let platform = Platform::load(Egl::symbols(&f))?;
            Ok(Egl { f, platform })
        }
    }

    fn symbols(f: &Functions) -> impl Fn(&std::ffi::CStr) -> Option<library::Symbol> + '_ {
        // SAFETY: the name is a string
        |name| library::Symbol::new(unsafe { (f.eglGetProcAddress)(name.as_ptr()) })
    }

    /// Finds the functions of extensions and of the GL
    pub fn symbol(&self) -> impl Fn(&std::ffi::CStr) -> Option<library::Symbol> + '_ {
        Egl::symbols(&self.f)
    }

    pub fn gl(&self) -> io::Result<Gl> {
        // SAFETY: that is what it finds
        unsafe { Gl::load(self.symbol()) }
    }

    pub fn error(&self, what: &str) -> io::Error {
        // SAFETY: no memory is involved
        let code = unsafe { (self.f.eglGetError)() };
        io::Error::other(format!("{what}: EGL error {code:#x}"))
    }

    /// Initialize the display that @native is for the platform. It is to be
    /// terminated
    pub fn display(&self, platform: u32, native: Handle) -> io::Result<Handle> {
        // SAFETY: @native is what the platform takes
        unsafe {
            let display = (self.platform.eglGetPlatformDisplayEXT)(platform, native, &NONE);
            let good =
                !display.is_null() && (self.f.eglInitialize)(display, null_mut(), null_mut()) != 0;
            good.then_some(display)
                .ok_or_else(|| self.error("no display"))
        }
    }

    /// Make contexts of the full GL from here on, or of its version for
    /// embedded systems
    pub fn choose_api(&self, gles: bool) {
        let api = if gles { OPENGL_ES_API } else { OPENGL_API };
        // SAFETY: no memory is involved
        unsafe { (self.f.eglBindAPI)(api) };
    }

    /// Null if there can be none
    pub fn context(
        &self,
        display: Handle,
        config: Handle,
        share: Handle,
        gles: bool,
        (major, minor): (c_int, c_int),
    ) -> Handle {
        let mut attributes = vec![CONTEXT_MAJOR_VERSION, major, CONTEXT_MINOR_VERSION, minor];
        if !gles {
            attributes.extend([CONTEXT_OPENGL_PROFILE_MASK, CONTEXT_OPENGL_CORE_PROFILE_BIT]);
        }
        attributes.push(NONE);
        // SAFETY: the list has its end
        unsafe { (self.f.eglCreateContext)(display, config, share, attributes.as_ptr()) }
    }
}
