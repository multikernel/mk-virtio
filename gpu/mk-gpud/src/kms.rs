// SPDX-License-Identifier: Apache-2.0
//! Output 0 on the screen of the machine, with no desktop in between
//!
//! The frames are textures of the display, which is another one of EGL. Each
//! is exported as a dma-buf, imported here, and drawn into a buffer that the
//! screen then shows.

use nix::poll::{poll, PollFd, PollFlags};
use std::cell::Cell;
use std::ffi::{c_char, c_int, c_uint, c_void};
use std::io;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd};
use std::ptr::null_mut;

use mkgl::egl::{self, Egl, Handle};
use mkgl::gl::{Frame, Gl, TEXTURE_2D};
use mkgl::library;

use crate::gpu::Panel;

const PLATFORM_GBM: u32 = 0x31D7;
const SURFACE_TYPE: c_int = 0x3033;
const WINDOW_BIT: c_int = 4;
const RENDERABLE_TYPE: c_int = 0x3040;
const OPENGL_BIT: c_int = 0x8;
const OPENGL_ES3_BIT: c_int = 0x40;
const RED_SIZE: c_int = 0x3024;
const GREEN_SIZE: c_int = 0x3023;
const BLUE_SIZE: c_int = 0x3022;
const NATIVE_VISUAL_ID: c_int = 0x302E;
const DRAW: c_int = 0x3059;
const READ: c_int = 0x305A;
const GL_TEXTURE_2D: u32 = 0x30B1;
const LINUX_DMA_BUF: u32 = 0x3270;
const WIDTH: c_int = 0x3057;
const HEIGHT: c_int = 0x3056;
const LINUX_DRM_FOURCC: c_int = 0x3271;
/// The descriptor of plane 0. Its offset and pitch follow, then plane 1
const DMA_BUF_PLANE0_FD: c_int = 0x3272;
/// The low half for plane 0. The high half follows, then plane 1
const DMA_BUF_PLANE0_MODIFIER: c_int = 0x3443;
/// The two sequences above do not go on for the fourth plane
const DMA_BUF_PLANE3_FD: c_int = 0x3440;

const FORMAT_XRGB8888: u32 = 0x3432_5258;
const USE_SCANOUT: u32 = 1;
const USE_RENDERING: u32 = 4;
const CONNECTED: u32 = 1;
const PAGE_FLIP_EVENT: u32 = 1;
const MODIFIER_INVALID: u64 = 0x00ff_ffff_ffff_ffff;

const PLANES: usize = 4;
/// An instance draws into a few buffers by turns
const IMPORTS: usize = 8;

#[repr(C)]
struct Resources {
    count_fbs: c_int,
    fbs: *mut u32,
    count_crtcs: c_int,
    crtcs: *mut u32,
    count_connectors: c_int,
    connectors: *mut u32,
}

/// Of which this is only the start
#[repr(C)]
struct Connector {
    id: u32,
    encoder: u32,
    kind: u32,
    kind_id: u32,
    connection: u32,
    size: [u32; 2],
    subpixel: u32,
    count_modes: c_int,
    modes: *mut Mode,
}

#[repr(C)]
struct Encoder {
    id: u32,
    kind: u32,
    crtc: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct Mode {
    clock: u32,
    horizontal: [u16; 5],
    vertical: [u16; 5],
    refresh: u32,
    flags: u32,
    kind: u32,
    name: [c_char; 32],
}

#[repr(C)]
struct EventContext {
    version: c_int,
    vblank: Option<extern "C" fn()>,
    page_flip: Option<extern "C" fn(c_int, c_uint, c_uint, c_uint, *mut c_void)>,
    page_flip2: Option<extern "C" fn()>,
    sequence: Option<extern "C" fn()>,
}

library! {
    Drm {
        fn drmModeGetResources(c_int) -> *mut Resources;
        fn drmModeFreeResources(*mut Resources);
        fn drmModeGetConnector(c_int, u32) -> *mut Connector;
        fn drmModeFreeConnector(*mut Connector);
        fn drmModeGetEncoder(c_int, u32) -> *mut Encoder;
        fn drmModeFreeEncoder(*mut Encoder);
        fn drmModeAddFB2(
            c_int, u32, u32, u32, *const u32, *const u32, *const u32, *mut u32, u32,
        ) -> c_int;
        fn drmModeRmFB(c_int, u32) -> c_int;
        fn drmModeSetCrtc(c_int, u32, u32, u32, u32, *mut u32, c_int, *mut Mode) -> c_int;
        fn drmModePageFlip(c_int, u32, u32, u32, *mut c_void) -> c_int;
        fn drmHandleEvent(c_int, *mut EventContext) -> c_int;
    }
}

library! {
    Gbm {
        fn gbm_create_device(c_int) -> Handle;
        fn gbm_device_destroy(Handle);
        fn gbm_surface_create(Handle, u32, u32, u32, u32) -> Handle;
        fn gbm_surface_destroy(Handle);
        fn gbm_surface_lock_front_buffer(Handle) -> Handle;
        fn gbm_surface_release_buffer(Handle, Handle);
        fn gbm_bo_get_handle(Handle) -> u64;
        fn gbm_bo_get_stride(Handle) -> u32;
    }
}

library! {
    Images {
        fn eglCreateImageKHR(Handle, Handle, u32, Handle, *const c_int) -> Handle;
        fn eglDestroyImageKHR(Handle, Handle) -> u32;
        fn eglExportDMABUFImageQueryMESA(
            Handle, Handle, *mut c_int, *mut c_int, *mut u64,
        ) -> u32;
        fn eglExportDMABUFImageMESA(Handle, Handle, *mut c_int, *mut c_int, *mut c_int) -> u32;
        fn glEGLImageTargetTexture2DOES(u32, Handle);
    }
}

struct Current {
    display: Handle,
    context: Handle,
    draw: Handle,
    read: Handle,
}

struct Import {
    /// The name of the texture in the display, 0 if that is gone
    source: u32,
    size: (i32, i32),
    texture: u32,
    image: Handle,
}

/// A buffer of the screen, and what the kernel calls it
struct Framebuffer {
    handle: u32,
    id: u32,
}

pub struct Kms {
    drm: Drm,
    gbm: Gbm,
    egl: Egl,
    images: Images,
    gl: Gl,
    card: OwnedFd,
    connector: u32,
    crtc: u32,
    mode: Mode,
    device: Handle,
    surface: Handle,
    display: Handle,
    context: Handle,
    window: Handle,
    framebuffers: Vec<Framebuffer>,
    /// The buffer that is on the screen or on its way there
    shown: Handle,
    mode_set: bool,
    /// The kernel tells that it is over through a pointer to this
    flipping: Box<Cell<bool>>,
    imports: Vec<Import>,
}

extern "C" fn flipped(_: c_int, _: c_uint, _: c_uint, _: c_uint, flipping: *mut c_void) {
    // SAFETY: what drmModePageFlip() was given, which is waited for
    unsafe { (*flipping.cast::<Cell<bool>>()).set(false) }
}

fn failed(what: &str) -> io::Error {
    let e = io::Error::last_os_error();
    io::Error::new(e.kind(), format!("{what}: {e}"))
}

impl Drm {
    /// The first connector with a screen, its CRTC, and the mode it prefers
    fn screen(&self, card: c_int) -> io::Result<(u32, u32, Mode)> {
        // SAFETY: the counts are those of the arrays, and what is freed is not
        // used again
        unsafe {
            let resources = (self.drmModeGetResources)(card);
            let Some(r) = resources.as_ref() else {
                return Err(failed("no display device"));
            };
            let mut found = None;
            for i in 0..r.count_connectors.max(0) as usize {
                let connector = (self.drmModeGetConnector)(card, *r.connectors.add(i));
                let Some(c) = connector.as_ref() else {
                    continue;
                };
                if c.connection == CONNECTED && c.count_modes > 0 && r.count_crtcs > 0 {
                    let encoder = (self.drmModeGetEncoder)(card, c.encoder);
                    let crtc = encoder.as_ref().map_or(0, |e| e.crtc);
                    if !encoder.is_null() {
                        (self.drmModeFreeEncoder)(encoder);
                    }
                    let crtc = if crtc != 0 { crtc } else { *r.crtcs };
                    found = Some((c.id, crtc, *c.modes));
                }
                (self.drmModeFreeConnector)(connector);
                if found.is_some() {
                    break;
                }
            }
            (self.drmModeFreeResources)(resources);
            found.ok_or_else(|| io::Error::other("no screen is connected"))
        }
    }
}

impl Kms {
    /// On a card whose DRM master we are
    pub fn new(card: BorrowedFd, gles: bool) -> io::Result<Kms> {
        // SAFETY: the types are those of xf86drmMode.h, gbm.h and
        // EGL/eglext.h, and the objects are used as these say. What is not
        // there yet is null, which drop() knows
        unsafe {
            let drm = Drm::load(library::open(c"libdrm.so.2")?)?;
            let (connector, crtc, mode) = drm.screen(card.as_raw_fd())?;
            let egl = Egl::load()?;
            let mut kms = Kms {
                drm,
                gbm: Gbm::load(library::open(c"libgbm.so.1")?)?,
                images: Images::load(egl.symbol())?,
                gl: egl.gl()?,
                egl,
                card: card.try_clone_to_owned()?,
                connector,
                crtc,
                mode,
                device: null_mut(),
                surface: null_mut(),
                display: null_mut(),
                context: null_mut(),
                window: null_mut(),
                framebuffers: Vec::new(),
                shown: null_mut(),
                mode_set: false,
                flipping: Box::default(),
                imports: Vec::new(),
            };
            kms.device = (kms.gbm.gbm_create_device)(card.as_raw_fd());
            if kms.device.is_null() {
                return Err(failed("no GBM device"));
            }
            let (w, h) = kms.size();
            let usage = USE_SCANOUT | USE_RENDERING;
            let (w, h) = (w as u32, h as u32);
            kms.surface = (kms.gbm.gbm_surface_create)(kms.device, w, h, FORMAT_XRGB8888, usage);
            if kms.surface.is_null() {
                return Err(failed("no GBM surface"));
            }
            kms.display = kms.egl.display(PLATFORM_GBM, kms.device)?;
            kms.egl.choose_api(gles);
            let config = kms.config(gles)?;
            let version = if gles { (3, 0) } else { (3, 3) };
            kms.context = kms
                .egl
                .context(kms.display, config, null_mut(), gles, version);
            let (display, surface) = (kms.display, kms.surface);
            kms.window = (kms.egl.f.eglCreateWindowSurface)(display, config, surface, &egl::NONE);
            if kms.context.is_null() || kms.window.is_null() {
                return Err(kms.egl.error("nothing to draw on"));
            }
            Ok(kms)
        }
    }

    fn size(&self) -> (i32, i32) {
        (self.mode.horizontal[0].into(), self.mode.vertical[0].into())
    }

    /// One whose buffers the screen can show
    fn config(&self, gles: bool) -> io::Result<Handle> {
        let api = if gles { OPENGL_ES3_BIT } else { OPENGL_BIT };
        #[rustfmt::skip]
        let wanted = [
            SURFACE_TYPE, WINDOW_BIT, RENDERABLE_TYPE, api,
            RED_SIZE, 8, GREEN_SIZE, 8, BLUE_SIZE, 8, egl::NONE,
        ];
        let mut configs = [null_mut(); 64];
        let mut count = 0;
        let f = &self.egl.f;
        // SAFETY: the list has its end, and there is room for as many
        unsafe {
            (f.eglChooseConfig)(
                self.display,
                wanted.as_ptr(),
                configs.as_mut_ptr(),
                configs.len() as c_int,
                &mut count,
            );
        }
        let fits = |config: &Handle| {
            let mut visual = 0;
            // SAFETY: there is room for one
            unsafe {
                (f.eglGetConfigAttrib)(self.display, *config, NATIVE_VISUAL_ID, &mut visual) != 0
                    && visual as u32 == FORMAT_XRGB8888
            }
        };
        let mut configs = configs.into_iter().take(count.max(0) as usize);
        let none = || self.egl.error("no config for the screen");
        configs.find(fits).ok_or_else(none)
    }

    fn current(&self) -> Current {
        let f = &self.egl.f;
        // SAFETY: no memory is involved
        unsafe {
            Current {
                display: (f.eglGetCurrentDisplay)(),
                context: (f.eglGetCurrentContext)(),
                draw: (f.eglGetCurrentSurface)(DRAW),
                read: (f.eglGetCurrentSurface)(READ),
            }
        }
    }

    fn restore(&self, c: &Current) {
        // SAFETY: they were current a moment ago
        unsafe { (self.egl.f.eglMakeCurrent)(c.display, c.draw, c.read, c.context) };
    }

    fn enter(&self) {
        // SAFETY: all of them are ours
        unsafe {
            (self.egl.f.eglMakeCurrent)(self.display, self.window, self.window, self.context)
        };
    }

    /// A list of attributes for a texture of the context that is current, and
    /// the descriptors in it
    fn export(&self, from: &Current, frame: &Frame) -> io::Result<(Vec<c_int>, Vec<OwnedFd>)> {
        let failed = |what| Err(self.egl.error(what));
        let (mut fourcc, mut planes, mut modifier) = (0, 0, 0u64);
        let (mut fds, mut strides, mut offsets) = ([-1; PLANES], [0; PLANES], [0; PLANES]);
        let i = &self.images;
        // SAFETY: there is room for all planes, whose number is checked before
        let exported = unsafe {
            let source = frame.texture as usize as Handle;
            let image = (i.eglCreateImageKHR)(
                from.display,
                from.context,
                GL_TEXTURE_2D,
                source,
                &egl::NONE,
            );
            if image.is_null() {
                return failed("a frame is no image");
            }
            let exported = (i.eglExportDMABUFImageQueryMESA)(
                from.display,
                image,
                &mut fourcc,
                &mut planes,
                &mut modifier,
            ) != 0
                && (1..=PLANES as c_int).contains(&planes)
                && (i.eglExportDMABUFImageMESA)(
                    from.display,
                    image,
                    fds.as_mut_ptr(),
                    strides.as_mut_ptr(),
                    offsets.as_mut_ptr(),
                ) != 0;
            (i.eglDestroyImageKHR)(from.display, image);
            exported
        };
        if !exported {
            return failed("a frame cannot be exported");
        }
        let (w, h) = frame.size;
        let mut list = vec![WIDTH, w, HEIGHT, h, LINUX_DRM_FOURCC, fourcc];
        for plane in 0..planes as usize {
            // Planes of one buffer may have its descriptor only once
            let fd = fds[..=plane].iter().rfind(|fd| **fd >= 0);
            let n = plane as c_int;
            let first = match plane {
                3 => DMA_BUF_PLANE3_FD,
                _ => DMA_BUF_PLANE0_FD + 3 * n,
            };
            list.extend([first, *fd.unwrap_or(&-1)]);
            list.extend([first + 1, offsets[plane], first + 2, strides[plane]]);
            if modifier != MODIFIER_INVALID {
                let low = DMA_BUF_PLANE0_MODIFIER + 2 * n;
                let (l, h) = (modifier as u32 as c_int, (modifier >> 32) as c_int);
                list.extend([low, l, low + 1, h]);
            }
        }
        list.push(egl::NONE);
        // SAFETY: the export has made them, and they are ours
        let fds = fds.into_iter().filter(|fd| *fd >= 0);
        let fds = fds.map(|fd| unsafe { OwnedFd::from_raw_fd(fd) }).collect();
        Ok((list, fds))
    }

    fn drop_import(&self, import: &Import) {
        self.gl.delete_texture(import.texture);
        // SAFETY: it is not used again
        unsafe { (self.images.eglDestroyImageKHR)(self.display, import.image) };
    }

    /// Our texture for a frame. Our context is current after that
    fn import(&mut self, from: &Current, frame: &Frame) -> io::Result<u32> {
        let same = |i: &&Import| (i.source, i.size) == (frame.texture, frame.size);
        if let Some(import) = self.imports.iter().find(same) {
            let texture = import.texture;
            self.enter();
            return Ok(texture);
        }
        let exported = self.export(from, frame);
        self.enter();
        let (list, _fds) = exported?;
        let gone = |i: &Import| i.source == 0 || i.source == frame.texture;
        while let Some(at) = self.imports.iter().position(gone) {
            let import = self.imports.remove(at);
            self.drop_import(&import);
        }
        if self.imports.len() == IMPORTS {
            let import = self.imports.remove(0);
            self.drop_import(&import);
        }
        // SAFETY: the list has its end, and its descriptors are still open
        let image = unsafe {
            let none = null_mut();
            let (display, list) = (self.display, list.as_ptr());
            (self.images.eglCreateImageKHR)(display, none, LINUX_DMA_BUF, none, list)
        };
        if image.is_null() {
            return Err(self.egl.error("a frame cannot be imported"));
        }
        let texture = self.gl.new_texture(None);
        // SAFETY: the new texture is bound, and the image is one
        unsafe { (self.images.glEGLImageTargetTexture2DOES)(TEXTURE_2D, image) };
        self.imports.push(Import {
            source: frame.texture,
            size: frame.size,
            texture,
            image,
        });
        Ok(texture)
    }

    fn wait_for_flip(&mut self) {
        let mut context = EventContext {
            version: 2,
            vblank: None,
            page_flip: Some(flipped),
            page_flip2: None,
            sequence: None,
        };
        while self.flipping.get() {
            let mut fds = [PollFd::new(self.card.as_fd(), PollFlags::POLLIN)];
            if poll(&mut fds, 100u16) == Ok(0) {
                // The kernel has lost it, or the screen
                self.flipping.set(false);
                return;
            }
            // SAFETY: it calls flipped(), for the flip of this very Kms
            unsafe { (self.drm.drmHandleEvent)(self.card.as_raw_fd(), &mut context) };
        }
    }

    fn framebuffer(&mut self, buffer: Handle) -> io::Result<u32> {
        // SAFETY: a buffer of our surface
        let (handle, stride) = unsafe {
            let handle = (self.gbm.gbm_bo_get_handle)(buffer) as u32;
            (handle, (self.gbm.gbm_bo_get_stride)(buffer))
        };
        if let Some(f) = self.framebuffers.iter().find(|f| f.handle == handle) {
            return Ok(f.id);
        }
        let (w, h) = self.size();
        let (handles, strides, mut id) = ([handle, 0, 0, 0], [stride, 0, 0, 0], 0);
        // SAFETY: there are four of each
        let code = unsafe {
            (self.drm.drmModeAddFB2)(
                self.card.as_raw_fd(),
                w as u32,
                h as u32,
                FORMAT_XRGB8888,
                handles.as_ptr(),
                strides.as_ptr(),
                [0; 4].as_ptr(),
                &mut id,
                0,
            )
        };
        if code != 0 {
            return Err(failed("no framebuffer"));
        }
        self.framebuffers.push(Framebuffer { handle, id });
        Ok(id)
    }

    /// Bring what was drawn onto the screen
    fn flip(&mut self) -> io::Result<()> {
        // SAFETY: what is swapped is ours and current
        let buffer = unsafe {
            (self.egl.f.eglSwapBuffers)(self.display, self.window);
            (self.gbm.gbm_surface_lock_front_buffer)(self.surface)
        };
        if buffer.is_null() {
            return Err(failed("no buffer for the screen"));
        }
        let result = self.framebuffer(buffer).and_then(|id| self.set(id));
        // The new one stays locked while it is shown, and the last one goes
        let unused = match result {
            Ok(()) => std::mem::replace(&mut self.shown, buffer),
            Err(_) => buffer,
        };
        if !unused.is_null() {
            // SAFETY: a buffer that was locked
            unsafe { (self.gbm.gbm_surface_release_buffer)(self.surface, unused) };
        }
        result
    }

    fn set(&mut self, framebuffer: u32) -> io::Result<()> {
        let card = self.card.as_raw_fd();
        let (crtc, drm) = (self.crtc, &self.drm);
        // SAFETY: there is one connector, and @flipping stays where it is
        // until the flip was waited for
        unsafe {
            if !self.mode_set {
                let (connector, mode) = (&mut self.connector, &mut self.mode);
                if (drm.drmModeSetCrtc)(card, crtc, framebuffer, 0, 0, connector, 1, mode) != 0 {
                    return Err(failed("the mode cannot be set"));
                }
                self.mode_set = true;
                return Ok(());
            }
            self.flipping.set(true);
            let flipping = (&raw const *self.flipping).cast_mut().cast();
            if (drm.drmModePageFlip)(card, crtc, framebuffer, PAGE_FLIP_EVENT, flipping) != 0 {
                self.flipping.set(false);
                return Err(failed("no page flip"));
            }
        }
        Ok(())
    }

    fn draw(&mut self, from: &Current, frame: Option<&Frame>) -> io::Result<()> {
        let texture = match frame {
            Some(frame) => Some(self.import(from, frame)?),
            None => {
                self.enter();
                None
            }
        };
        self.wait_for_flip();
        let (w, h) = self.size();
        self.gl.set_viewport(w, h);
        match (texture, frame) {
            (Some(texture), Some(frame)) => self.gl.draw(&Frame { texture, ..*frame }, w, h),
            _ => self.gl.clear(),
        }
        self.flip()
    }

    /// Show one frame, to know that it works
    pub fn start(&mut self) -> io::Result<()> {
        let from = self.current();
        let result = self.draw(&from, None);
        self.restore(&from);
        result
    }
}

impl Panel for Kms {
    fn present(&mut self, frame: Option<&Frame>) {
        let from = self.current();
        if let Err(e) = self.draw(&from, frame) {
            eprintln!("mk-gpud: the screen: {e}");
        }
        self.restore(&from);
    }

    fn forget(&mut self, texture: Option<u32>) {
        for import in &mut self.imports {
            if texture.is_none_or(|t| t == import.source) {
                import.source = 0;
            }
        }
    }
}

impl Drop for Kms {
    fn drop(&mut self) {
        let from = self.current();
        if !self.window.is_null() && !self.context.is_null() {
            self.enter();
            self.wait_for_flip();
            for import in std::mem::take(&mut self.imports) {
                self.drop_import(&import);
            }
        }
        // SAFETY: each is ours, and nothing uses it after that
        unsafe {
            if !self.display.is_null() {
                let f = &self.egl.f;
                (f.eglMakeCurrent)(self.display, null_mut(), null_mut(), null_mut());
                if !self.window.is_null() {
                    (f.eglDestroySurface)(self.display, self.window);
                }
                if !self.context.is_null() {
                    (f.eglDestroyContext)(self.display, self.context);
                }
            }
            for f in &self.framebuffers {
                (self.drm.drmModeRmFB)(self.card.as_raw_fd(), f.id);
            }
            if !self.shown.is_null() {
                (self.gbm.gbm_surface_release_buffer)(self.surface, self.shown);
            }
            if !self.surface.is_null() {
                (self.gbm.gbm_surface_destroy)(self.surface);
            }
            if !self.display.is_null() {
                (self.egl.f.eglTerminate)(self.display);
            }
            if !self.device.is_null() {
                (self.gbm.gbm_device_destroy)(self.device);
            }
        }
        if !from.display.is_null() {
            self.restore(&from);
        }
    }
}
