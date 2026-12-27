// SPDX-License-Identifier: Apache-2.0
//! GL contexts without a desktop

use std::ffi::{c_int, c_void};
use std::io;
use std::ptr::null_mut;

use crate::egl::{Egl, Handle};
use crate::gl::Gl;

/// The contexts of a renderer, which share their objects with one that is the
/// display's own
pub trait Contexts {
    /// Null if there can be none
    fn create(&self, version: (c_int, c_int)) -> *mut c_void;
    fn destroy(&self, context: *mut c_void);
    /// Null for the display's own
    fn make_current(&self, context: *mut c_void) -> bool;
    fn gl(&self) -> &Gl;
    fn is_gles(&self) -> bool;
}

const PLATFORM_SURFACELESS_MESA: u32 = 0x31DD;

pub struct Headless {
    egl: Egl,
    gl: Gl,
    display: Handle,
    own: Handle,
    gles: bool,
}

impl Contexts for Headless {
    fn create(&self, version: (c_int, c_int)) -> *mut c_void {
        let config = null_mut();
        self.egl
            .context(self.display, config, self.own, self.gles, version)
    }

    fn destroy(&self, context: *mut c_void) {
        // SAFETY: one that create() has made
        unsafe { (self.egl.f.eglDestroyContext)(self.display, context) };
    }

    fn make_current(&self, context: *mut c_void) -> bool {
        let context = if context.is_null() { self.own } else { context };
        // SAFETY: one that create() has made, or ours
        unsafe { (self.egl.f.eglMakeCurrent)(self.display, null_mut(), null_mut(), context) != 0 }
    }

    fn gl(&self) -> &Gl {
        &self.gl
    }

    fn is_gles(&self) -> bool {
        self.gles
    }
}

impl Drop for Headless {
    fn drop(&mut self) {
        // SAFETY: the display is ours, and takes its contexts along
        unsafe {
            (self.egl.f.eglMakeCurrent)(self.display, null_mut(), null_mut(), null_mut());
            (self.egl.f.eglTerminate)(self.display);
        }
    }
}

impl Headless {
    pub fn new() -> io::Result<Headless> {
        let egl = Egl::load()?;
        let display = egl.display(PLATFORM_SURFACELESS_MESA, null_mut())?;
        let mut contexts = Headless {
            gl: egl.gl()?,
            egl,
            display,
            own: null_mut(),
            gles: false,
        };
        for (gles, version) in [(false, (3, 3)), (true, (3, 0))] {
            contexts.gles = gles;
            contexts.egl.choose_api(gles);
            contexts.own = contexts.create(version);
            if !contexts.own.is_null() {
                break;
            }
        }
        if contexts.own.is_null() || !contexts.make_current(null_mut()) {
            return Err(contexts.egl.error("no GL context"));
        }
        Ok(contexts)
    }
}
